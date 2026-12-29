use std::ops::ControlFlow;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::controls::{Control, Interrupt};
use crate::{Halt, Interrupting, Interruption, Outcome};

/// How fine a scope or event is, from the coarsest to the finest; a log's threshold keeps every
/// line at or above it. A scope's parts are its children at a finer level.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// An event the caller should know of: a value clamped, a direction left unidentified. No scope
    /// is a warning.
    Warn,
    /// The call and its phases; what it was given and what it produced: the problem's size, the
    /// method chosen, the final residual.
    Info,
    /// One part of a phase, such as one block, and what that part saw.
    Debug,
    /// Anything finer.
    Trace,
}

/// An algorithm's scopes, and the events that happen inside them.
pub trait Reports: 'static {
    /// What happens inside a scope.
    type Event;
    /// The scope's name, the same for every scope of its kind, such as `"sweep"` for every
    /// `Sweep { block }`.
    fn name(&self) -> &'static str;

    /// How fine the scope is; [`Level::Info`] unless the vocabulary says.
    fn level(&self) -> Level {
        Level::Info
    }
}

/// A vocabulary that calls in vocabulary `I` nest in: it reads their scopes and events as its own.
pub trait Nests<I: Reports>: Reports {
    /// The inner scope as one of this vocabulary.
    fn scope(inner: &I) -> Self;
    /// The inner event as one of this vocabulary.
    fn event(inner: &I::Event) -> Self::Event;

    /// The level an inner event reported at `inner` has in this vocabulary; unchanged unless it
    /// says.
    fn event_level(inner: Level) -> Level {
        inner
    }
}

/// Every vocabulary reads itself unchanged.
impl<S: Reports + Clone> Nests<S> for S
where
    S::Event: Clone,
{
    fn scope(inner: &S) -> S {
        inner.clone()
    }
    fn event(inner: &S::Event) -> S::Event {
        inner.clone()
    }
}

/// How far a scope has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    /// Units of work done.
    pub done: u64,
    /// Units of work in all, when known.
    pub total: Option<u64>,
    /// What a unit is: "domains", "vertices".
    pub unit: &'static str,
}

/// How close an iterative scope is to converging: its latest `estimate` of the error, and the `tol`
/// it stops at. Unlike a [`Progress`], it does not add up across scopes, and it may go back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Convergence {
    /// The latest estimate of the error.
    pub estimate: f64,
    /// The error at which it stops.
    pub tol: f64,
}

/// How a scope ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// It ran to the end.
    Completed,
    /// Its call was interrupted while it ran; for a twin, the nested call (see [`Scope::nest`]).
    Interrupted(Interruption),
    /// It returned an error without an interruption.
    Failed,
    /// A panic unwound through it.
    Unwound,
}

/// A scope's end, as its listener hears of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Closed {
    /// The scope's [`Reports::name`].
    pub name: &'static str,
    /// How it ended.
    pub ended: Ended,
    /// From its start to its end.
    pub elapsed: Duration,
}

/// Hears what an algorithm reports; it can never interrupt it. Every method has a default.
///
/// Several threads may call a listener at once: keep its state in atomics or behind a mutex. The
/// events of one thread arrive in the order it reported them, those of several interleave, so an
/// event carries what puts it in order (a block, a column).
///
/// A panic in a listener or a token propagates like one in the algorithm; one raised while another
/// unwinds is swallowed, so the process does not abort.
pub trait Listen<S: Reports>: Sync {
    /// What hears a scope that starts: the call's root, asked of the listener the caller passed,
    /// or a scope inside the one this listener hears.
    fn open(&self, _scope: &S) -> Opened<'_, S> {
        Opened::Same
    }

    /// The scope's latest progress, heard in order and by one thread at a time. The scope's other
    /// threads go on counting as it runs, and the next progress is the latest by then, so it may
    /// skip counts, never the last. It may use rayon, whose waits can run other tasks of the call.
    fn progress(&self, _progress: Progress) {}

    /// The scope's latest convergence.
    fn converge(&self, _convergence: Convergence) {}

    /// Whether it hears an event at `level`; asked before the event is built, so an event no
    /// listener hears costs one branch. A listener that takes events says so here: by default it
    /// hears none.
    fn hears(&self, _level: Level) -> bool {
        false
    }

    /// Something the algorithm reports, at a `level` it [`hears`](Self::hears).
    fn event(&self, _level: Level, _event: &S::Event) {}

    /// The scope ended; called once for each scope heard open, last, also where the other listener
    /// of a pair panics.
    fn closed(&self, _closed: Closed) {}
}

/// What [`Listen::open`] decides for a scope that starts.
pub enum Opened<'o, S: Reports> {
    /// This listener hears the scope, as it hears its parent.
    Same,
    /// Nothing of this listener hears the scope or anything inside it.
    Skip,
    /// This child hears the scope and everything inside it.
    With(Box<dyn Listen<S> + 'o>),
}

impl<'o, S: Reports> Opened<'o, S> {
    fn heard_by<L: Listen<S> + ?Sized>(self, listener: &'o L) -> Option<Box<dyn Listen<S> + 'o>> {
        match self {
            Self::Same => Some(Box::new(listener)),
            Self::Skip => None,
            Self::With(child) => Some(child),
        }
    }
}

/// What hears a scope that starts inside the one `listener` hears, as `listener` decides.
pub fn hear<'o, S: Reports, L: Listen<S> + ?Sized>(
    listener: &'o L,
    scope: &S,
) -> Option<Box<dyn Listen<S> + 'o>> {
    listener.open(scope).heard_by(listener)
}

/// Hears nothing.
impl<S: Reports> Listen<S> for () {
    fn open(&self, _: &S) -> Opened<'_, S> {
        Opened::Skip
    }
}

macro_rules! forwards {
    ($($wrapper:ty),*) => {$(
        impl<S: Reports, L: Listen<S> + ?Sized> Listen<S> for $wrapper {
            fn open(&self, scope: &S) -> Opened<'_, S> {
                (**self).open(scope)
            }
            fn progress(&self, progress: Progress) {
                (**self).progress(progress)
            }
            fn converge(&self, convergence: Convergence) {
                (**self).converge(convergence)
            }
            fn hears(&self, level: Level) -> bool {
                (**self).hears(level)
            }
            fn event(&self, level: Level, event: &S::Event) {
                (**self).event(level, event)
            }
            fn closed(&self, closed: Closed) {
                (**self).closed(closed)
            }
        }
    )*};
}

forwards!(&L, Box<L>);

/// Both hear everything, the first first.
impl<S: Reports, A: Listen<S>, B: Listen<S>> Listen<S> for (A, B) {
    fn open(&self, scope: &S) -> Opened<'_, S> {
        let a = self.0.open(scope);
        // A first that already heard the scope open hears it end, as the scope's drop would have told it.
        let b = match panic::catch_unwind(AssertUnwindSafe(|| self.1.open(scope))) {
            Ok(b) => b,
            Err(panic) => {
                if let Some(a) = a.heard_by(&self.0) {
                    a.closed(Closed {
                        name: scope.name(),
                        ended: Ended::Unwound,
                        elapsed: Duration::ZERO,
                    });
                }
                panic::resume_unwind(panic)
            }
        };
        match (a, b) {
            (Opened::Same, Opened::Same) => Opened::Same,
            (Opened::Skip, Opened::Skip) => Opened::Skip,
            (a, b) => Opened::With(Box::new((
                a.heard_by(&self.0).unwrap_or_else(|| Box::new(())),
                b.heard_by(&self.1).unwrap_or_else(|| Box::new(())),
            ))),
        }
    }
    fn progress(&self, progress: Progress) {
        self.0.progress(progress);
        self.1.progress(progress);
    }
    fn converge(&self, convergence: Convergence) {
        self.0.converge(convergence);
        self.1.converge(convergence);
    }
    fn hears(&self, level: Level) -> bool {
        self.0.hears(level) || self.1.hears(level)
    }
    fn event(&self, level: Level, event: &S::Event) {
        if self.0.hears(level) {
            self.0.event(level, event);
        }
        if self.1.hears(level) {
            self.1.event(level, event);
        }
    }
    fn closed(&self, closed: Closed) {
        // Each hears its close even if the other panics, so a recording's tree stays whole.
        let first = panic::catch_unwind(AssertUnwindSafe(|| self.0.closed(closed)));
        self.1.closed(closed);
        first.unwrap_or_else(|panic| panic::resume_unwind(panic));
    }
}

// One call: what may interrupt it, and its first interruption, which every later check repeats.
struct Call<'c> {
    interrupt: &'c (dyn Interrupt + 'c),
    latch: OnceLock<Interruption>,
}

// A scope's own child listener, or its parent's, borrowed unboxed.
enum Listener<'s, S: Reports> {
    Own(Box<dyn Listen<S> + 's>),
    Parents(&'s (dyn Listen<S> + 's)),
}

impl<'s, S: Reports> Listener<'s, S> {
    fn get(&self) -> &(dyn Listen<S> + 's) {
        match self {
            Self::Own(own) => &**own,
            Self::Parents(parents) => *parents,
        }
    }
}

// What hears a scope, since when, and the scope's name for its close.
struct Heard<'s, S: Reports> {
    listener: Listener<'s, S>,
    opened: Instant,
    name: &'static str,
}

/// An algorithm's side of one scope: it reports here and checks here.
pub struct Scope<'s, S: Reports> {
    heard: Option<Heard<'s, S>>,
    call: &'s Call<'s>,
    // How it ended, when known before the drop; otherwise the drop infers it.
    ended: OnceLock<Ended>,
    // The part of an outer count this scope is, which its own count fills.
    fills: Option<&'s Part<'s, S>>,
    // Its one count, once open.
    counted: OnceLock<Counted>,
    done: Relay<Done>,
}

// How far a scope's count has got, and the progress its listener has not heard yet.
#[derive(Default)]
struct Done {
    units: u64,
    unheard: Option<Progress>,
}

// A scope's count: what it states, and each thread's units its listener has not heard, for a count
// long enough to be heard a step at a time.
struct Counted {
    total: Option<u64>,
    unit: &'static str,
    unheard: Box<[Slot]>,
}

// One thread's units, on a cache line of its own: through one lock, 2^18 parts of 4 units on four
// threads ran 70% slower, and on one shared counter 31%.
#[derive(Default)]
#[repr(align(128))]
struct Slot(AtomicUsize);

// Reports a long count makes, about.
const REPORTS: u64 = 1 << 10;

impl Counted {
    // Unheard, a count is kept by no one: its threads share nothing.
    fn new(total: Option<u64>, unit: &'static str, heard: bool) -> Self {
        let threads = match step(total) {
            _ if !heard => 0,
            ..=1 => 0,
            _ => thread::available_parallelism().map_or(1, usize::from),
        };
        Counted {
            total,
            unit,
            unheard: (0..threads).map(|_| Slot::default()).collect(),
        }
    }

    // `by` more on this thread's slot, and what is due to be heard.
    #[inline]
    fn due(&self, by: usize) -> usize {
        if self.unheard.is_empty() {
            return by;
        }
        let Slot(slot) = &self.unheard[thread_number() % self.unheard.len()];
        match slot.fetch_add(by, Ordering::Relaxed) + by {
            unheard if (unheard as u64) < step(self.total) => 0,
            _ => slot.swap(0, Ordering::Relaxed),
        }
    }

    fn rest(&self) -> usize {
        let taken = |Slot(slot): &Slot| slot.swap(0, Ordering::Relaxed);
        self.unheard.iter().map(taken).sum()
    }
}

// This thread's number, in the order threads first counted.
#[inline]
fn thread_number() -> usize {
    static THREADS: AtomicUsize = AtomicUsize::new(0);
    thread_local!(static NUMBER: usize = THREADS.fetch_add(1, Ordering::Relaxed));
    NUMBER.with(|number| *number)
}

// The units a count of `total` is heard at a time.
fn step(total: Option<u64>) -> u64 {
    total.map_or(1, |total| total / REPORTS)
}

/// Runs `body` as one call named `root` under `control`, and returns what it returns: an error
/// that carries an interruption, the call's own or one an inner call carried out with `?`, ends
/// the call interrupted with that reason, and any other error ends it failed.
///
/// # Errors
/// The body's error.
pub fn try_run<S: Reports, R, E: Interrupting>(
    control: Control<'_, S>,
    root: S,
    body: impl FnOnce(&Scope<'_, S>) -> Result<R, E>,
) -> Result<R, E> {
    let call = Call {
        interrupt: control.interrupt(),
        latch: OnceLock::new(),
    };
    let scope = Scope::new(Some(control.listen()), &root, &call, None);
    let result = body(&scope);
    debug_assert!(
        result.is_err() || call.latch.get().is_none(),
        "a check returned Err({:?}), but the body returned Ok: propagate check()'s Err with `?`",
        call.latch.get()
    );
    scope.close(&result);
    result
}

/// As [`try_run`], for a body whose error is [`Halt`]: every interruption ends the call as
/// [`Outcome::Interrupted`], so only the algorithm's own error comes out.
///
/// # Errors
/// The algorithm's own error, [`Halt::Own`].
pub fn run_fallible<S: Reports, R, E>(
    control: Control<'_, S>,
    root: S,
    body: impl FnOnce(&Scope<'_, S>) -> Result<R, Halt<E>>,
) -> Result<Outcome<R>, E> {
    match try_run(control, root, body) {
        Ok(result) => Ok(Outcome::Completed(result)),
        Err(Halt::Interruption(reason)) => Ok(Outcome::Interrupted {
            reason,
            residue: (),
        }),
        Err(Halt::Own(error)) => Err(error),
    }
}

/// As [`try_run`], for a body whose only error is an interruption, as an [`Outcome`]:
/// [`Outcome::holding`] attaches the state a resumable call leaves.
pub fn run<S: Reports, R>(
    control: Control<'_, S>,
    root: S,
    body: impl FnOnce(&Scope<'_, S>) -> Result<R, Interruption>,
) -> Outcome<R> {
    match try_run(control, root, body) {
        Ok(result) => Outcome::Completed(result),
        Err(reason) => Outcome::Interrupted {
            reason,
            residue: (),
        },
    }
}

impl<'s, S: Reports> Scope<'s, S> {
    // `scope`, heard as `parent` decides.
    fn new(
        parent: Option<&'s (dyn Listen<S> + 's)>,
        scope: &S,
        call: &'s Call<'s>,
        fills: Option<&'s Part<'s, S>>,
    ) -> Self {
        let heard = parent.and_then(|parent| {
            // Before anything hears it open: a name that panics leaves nothing to close.
            let name = scope.name();
            let listener = match parent.open(scope) {
                Opened::Same => Listener::Parents(parent),
                Opened::Skip => return None,
                Opened::With(child) => Listener::Own(child),
            };
            Some(Heard {
                listener,
                opened: Instant::now(),
                name,
            })
        });
        Scope {
            heard,
            call,
            ended: OnceLock::new(),
            fills,
            counted: OnceLock::new(),
            done: Relay::default(),
        }
    }

    /// Runs `body` as a part with its own start and end, which follows from what `body` returns.
    ///
    /// # Errors
    /// `body`'s error.
    pub fn within<R, E: Interrupting>(
        &self,
        scope: S,
        body: impl FnOnce(&Scope<'_, S>) -> Result<R, E>,
    ) -> Result<R, E> {
        let child = Scope::new(self.listener(), &scope, self.call, None);
        let result = body(&child);
        child.close(&result);
        result
    }

    /// As [`nest`](Self::nest), for a part of your own code in vocabulary `I`: `body` runs in the
    /// inner call's root `root`, which opens inside this scope.
    ///
    /// # Errors
    /// `body`'s error.
    pub fn nest_as<I: Reports, R, E: Interrupting>(
        &self,
        root: I,
        body: impl FnOnce(&Scope<'_, I>) -> Result<R, E>,
    ) -> Result<R, E>
    where
        S: Nests<I>,
    {
        self.nest(|control| try_run(control, root, body))
    }

    /// This scope's count of its work, each unit a `unit` ("domains", "vertices"), and `None` for
    /// a `total` that is unknown: it opens as none done, and the [`Work`] it returns counts.
    ///
    /// A scope has one count: work counted in another unit is a part of its own, in
    /// [`within`](Self::within). Debug builds panic on a second count, an inlined call's
    /// ([`nest_inline`](Self::nest_inline)) included where something hears it.
    pub fn count(&self, total: impl Into<Option<usize>>, unit: &'static str) -> Work<'_, S> {
        let total = total.into().map(|total| total as u64);
        self.counts(Counted::new(total, unit, self.reports()));
        self.report(|_| 0, total, unit);
        Work {
            scope: self,
            part: None,
        }
    }

    // Its one count, its own or an inlined root's.
    fn counts(&self, counted: Counted) {
        let unit = counted.unit;
        let first = self.counted.set(counted).is_ok();
        debug_assert!(
            first,
            "a scope has one count, and this one already counts: count {unit} in a part of its own"
        );
    }

    // Reports the units `due` finds of its count.
    fn advance(&self, due: impl FnOnce(&Counted) -> usize) {
        if let Some(counted) = self.counted.get() {
            match due(counted) as u64 {
                0 => {}
                due => self.report(|done| done + due, counted.total, counted.unit),
            }
        }
    }

    // Whether anything takes its count.
    fn reports(&self) -> bool {
        self.heard.is_some() || self.fills.is_some()
    }

    // A report another thread is handing over meanwhile takes this one along.
    fn report(&self, next: impl FnOnce(u64) -> u64, total: Option<u64>, unit: &'static str) {
        if !self.reports() {
            return;
        }
        let count = |done: &mut Done| {
            done.units = next(done.units);
            done.unheard = Some(Progress {
                done: done.units,
                total,
                unit,
            });
        };
        self.done.hand_over(
            count,
            |done| done.unheard.take(),
            |progress| {
                if let Some(listener) = self.listener() {
                    listener.progress(progress);
                }
                if let (Some(part), Some(total)) = (self.fills, progress.total) {
                    part.fill(progress.done, total);
                }
            },
        );
    }

    /// This scope's convergence to `tol`, for an iterative scope whose work is not a count of
    /// units: the [`Target`] it returns takes each error estimate.
    pub fn converge(&self, tol: f64) -> Target<'_, S> {
        Target { scope: self, tol }
    }

    fn estimate(&self, convergence: Convergence) {
        if let Some(listener) = self.listener() {
            listener.converge(convergence);
        }
    }

    /// Reports, at `level`, the event `event` builds, building it only if something hears that
    /// level: below every listener's threshold, it costs one branch.
    pub fn event(&self, level: Level, event: impl FnOnce() -> S::Event) {
        if let Some(listener) = self.listener() {
            if listener.hears(level) {
                listener.event(level, &event());
            }
        }
    }

    /// [`event`](Self::event) at [`Level::Warn`].
    pub fn warn(&self, event: impl FnOnce() -> S::Event) {
        self.event(Level::Warn, event);
    }

    /// [`event`](Self::event) at [`Level::Info`].
    pub fn info(&self, event: impl FnOnce() -> S::Event) {
        self.event(Level::Info, event);
    }

    /// [`event`](Self::event) at [`Level::Debug`].
    pub fn debug(&self, event: impl FnOnce() -> S::Event) {
        self.event(Level::Debug, event);
    }

    /// [`event`](Self::event) at [`Level::Trace`].
    pub fn trace(&self, event: impl FnOnce() -> S::Event) {
        self.event(Level::Trace, event);
    }

    /// Whether anything hears an event at `level` here: for facts several events share.
    pub fn hears(&self, level: Level) -> bool {
        self.listener()
            .is_some_and(|listener| listener.hears(level))
    }

    /// A safe point, where the call's control may interrupt it.
    ///
    /// # Errors
    /// The call's first interruption, once one has interrupted it.
    pub fn check(&self) -> Result<(), Interruption> {
        match self.latched() {
            ControlFlow::Break(reason) => Err(reason),
            ControlFlow::Continue(()) => Ok(()),
        }
    }

    /// The control for an instrumented inner call in vocabulary `I`, which `body` runs: each scope
    /// of the inner call has a twin in this tree, its root's twin inside this scope, which hears
    /// its progress and events and ends as that scope ended; its checks are this call's.
    ///
    /// An inner call that pairs this control's [`interrupt`](Control::interrupt) with a token of
    /// its own may end interrupted while this call goes on: its twins end interrupted, and `body`
    /// decides. Handled, this call continues; carried out with `?`, this call ends interrupted
    /// with that reason.
    ///
    /// # Errors
    /// `body`'s error.
    pub fn nest<I: Reports, R, E>(
        &self,
        body: impl FnOnce(Control<'_, I>) -> Result<R, E>,
    ) -> Result<R, E>
    where
        S: Nests<I>,
    {
        let nest = Nest::<S>::new(self);
        body(Control::new(&nest, &nest))
    }

    /// As [`nest`](Self::nest), for an inner call that is this scope's own work: its root opens no
    /// scope here. What the root counts, converges on and reports is this scope's, and the scopes
    /// inside it open inside this one. A scope that counts its own work has no room for a root's
    /// count: nest such a call in a scope of its own.
    ///
    /// # Errors
    /// `body`'s error.
    pub fn nest_inline<I: Reports, R, E>(
        &self,
        body: impl FnOnce(Control<'_, I>) -> Result<R, E>,
    ) -> Result<R, E>
    where
        S: Nests<I>,
    {
        let inline = Nest::<S, true>::new(self);
        body(Control::new(&inline, &inline))
    }

    fn listener(&self) -> Option<&(dyn Listen<S> + 's)> {
        self.heard.as_ref().map(|heard| heard.listener.get())
    }

    // The call's interruption, or else what its control says, which then latches.
    fn latched(&self) -> ControlFlow<Interruption> {
        if let Some(&reason) = self.call.latch.get() {
            return ControlFlow::Break(reason);
        }
        self.call
            .interrupt
            .check()
            .map_break(|reason| *self.call.latch.get_or_init(|| reason))
    }

    // Ends as `result` says, closing on drop: interrupted with the reason its error carries.
    fn close<R, E: Interrupting>(self, result: &Result<R, E>) {
        if cfg!(debug_assertions) {
            // The call's own reason, or any: a type that loses it shows in an uninterrupted call too.
            let latched = self.call.latch.get().copied();
            let reason = latched.unwrap_or(Interruption::Requested);
            assert_eq!(
                E::from(reason).interruption(),
                Some(reason),
                "Interrupting::interruption must find the interruption From<Interruption> wrapped in {}",
                std::any::type_name::<E>()
            );
        }
        let interrupted = result.as_ref().err().and_then(Interrupting::interruption);
        let _ = self.ended.set(match (result, interrupted) {
            (Ok(_), _) => Ended::Completed,
            (Err(_), Some(reason)) => Ended::Interrupted(reason),
            (Err(_), None) => Ended::Failed,
        });
    }
}

/// A scope's count, from [`Scope::count`], or a part's steps, from [`Part::count`]. It counts from
/// any thread. Its listener hears it in order: each report of a short count, a few thousand at most
/// of a long one, less those a newer one overtakes while the listener is busy, and all that was
/// counted as the scope ends.
pub struct Work<'w, S: Reports> {
    scope: &'w Scope<'w, S>,
    // The part whose steps it counts, if not the scope's own units.
    part: Option<&'w Part<'w, S>>,
}

impl<'w, S: Reports> Work<'w, S> {
    /// `by` more units done.
    #[inline]
    pub fn advance(&self, by: usize) {
        match self.part {
            _ if !self.scope.reports() => {}
            None => self.scope.advance(|counted| counted.due(by)),
            Some(part) => {
                let done = part.steps.fetch_add(by, Ordering::Relaxed) + by;
                part.fill(done as u64, part.total.load(Ordering::Relaxed) as u64);
            }
        }
    }

    /// Every unit done: the total, whatever was counted so far.
    pub fn complete(&self) {
        if let Some(part) = self.part {
            part.complete();
        } else if let Some(counted) = self.scope.counted.get() {
            let rest = counted.rest() as u64;
            let next = |done| counted.total.unwrap_or_else(|| done + rest);
            self.scope.report(next, counted.total, counted.unit);
        }
    }

    /// Runs `body` as the part `scope` that is one unit, counted once it returns `Ok`.
    ///
    /// # Errors
    /// `body`'s error.
    pub fn within<R, E: Interrupting>(
        &self,
        scope: S,
        body: impl FnOnce(&Scope<'_, S>) -> Result<R, E>,
    ) -> Result<R, E> {
        self.part(1).within(scope, body)
    }

    /// A part of the work that is `units` of this count, and moves it while it runs: so a count
    /// keeps moving inside one part that is most of the work.
    #[inline]
    pub fn part(&self, units: usize) -> Part<'w, S> {
        Part {
            whole: *self,
            units,
            filled: AtomicUsize::new(0),
            steps: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
        }
    }
}

/// Part of a count, worth some of its units, from [`Work::part`]. It fills as its own work goes,
/// halfway through at half its units, whatever that work is counted in: a scope's count, run in
/// [`within`](Self::within), or steps of a part too small for a scope, from [`count`](Self::count).
/// It is full only once it completes; one that fails leaves what it filled.
#[must_use = "a part counts nothing until it runs or completes"]
pub struct Part<'p, S: Reports> {
    whole: Work<'p, S>,
    units: usize,
    filled: AtomicUsize,
    // Of its own, when it counts them.
    steps: AtomicUsize,
    total: AtomicUsize,
}

impl<S: Reports> Part<'_, S> {
    /// Runs `body` as the scope `scope`, whose count fills the part, and completes it once `body`
    /// returns `Ok`.
    ///
    /// # Errors
    /// `body`'s error.
    pub fn within<R, E: Interrupting>(
        &self,
        scope: S,
        body: impl FnOnce(&Scope<'_, S>) -> Result<R, E>,
    ) -> Result<R, E> {
        let outer = self.whole.scope;
        // A single unit fills only as it completes.
        let fills = (self.units > 1 && outer.reports()).then_some(self);
        let child = Scope::new(outer.listener(), &scope, outer.call, fills);
        let result = body(&child);
        child.close(&result);
        if result.is_ok() {
            self.complete();
        }
        result
    }

    /// The part's own `total` steps, which fill it. Debug builds panic on a second count.
    pub fn count(&self, total: usize) -> Work<'_, S> {
        let before = self.total.swap(total, Ordering::Relaxed);
        debug_assert_eq!(
            before, 0,
            "a part has one count, and this one already counts"
        );
        Work {
            scope: self.whole.scope,
            part: Some(self),
        }
    }

    /// All its units done.
    #[inline]
    pub fn complete(&self) {
        self.fill_to(self.units);
    }

    // `done` of its own `total` done: that share of its units, the last kept for its completion.
    fn fill(&self, done: u64, total: u64) {
        let share = (self.units as u128 * u128::from(done)).checked_div(u128::from(total));
        let most = self.units.saturating_sub(1);
        self.fill_to(share.map_or(0, |share| share.min(most as u128) as usize));
    }

    // Never back: threads may bring their shares out of order.
    #[inline]
    fn fill_to(&self, units: usize) {
        if !self.whole.scope.reports() {
            return;
        }
        let before = self.filled.fetch_max(units, Ordering::Relaxed);
        if units > before {
            self.whole.advance(units - before);
        }
    }
}

impl<S: Reports> std::fmt::Debug for Part<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Part")
            .field("units", &self.units)
            .field("filled", &self.filled)
            .finish_non_exhaustive()
    }
}

impl<S: Reports> Clone for Work<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: Reports> Copy for Work<'_, S> {}

impl<S: Reports> std::fmt::Debug for Work<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Work").finish_non_exhaustive()
    }
}

/// A scope's convergence to a tolerance, from [`Scope::converge`].
#[must_use = "a target reports nothing until it takes an estimate"]
pub struct Target<'t, S: Reports> {
    scope: &'t Scope<'t, S>,
    tol: f64,
}

impl<S: Reports> Target<'_, S> {
    /// The latest error estimate, which stops at the tolerance; it may go back.
    pub fn estimate(&self, estimate: f64) {
        self.scope.estimate(Convergence {
            estimate,
            tol: self.tol,
        });
    }
}

impl<S: Reports> Clone for Target<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: Reports> Copy for Target<'_, S> {}

impl<S: Reports> std::fmt::Debug for Target<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("tol", &self.tol)
            .finish_non_exhaustive()
    }
}

impl<S: Reports> Drop for Scope<'_, S> {
    fn drop(&mut self) {
        let unwinding = thread::panicking();
        // What its threads counted and no report has carried.
        let flushed = panic::catch_unwind(AssertUnwindSafe(|| self.advance(Counted::rest)));
        // Taken, so a listener that panics as it drops does so in here.
        let closed = panic::catch_unwind(AssertUnwindSafe(|| {
            let Some(heard) = self.heard.take() else {
                return;
            };
            let ended = match (self.ended.get(), unwinding, self.call.latch.get()) {
                (Some(&ended), _, _) => ended,
                (None, true, _) => Ended::Unwound,
                (None, false, Some(&reason)) => Ended::Interrupted(reason),
                (None, false, None) => Ended::Failed,
            };
            heard.listener.get().closed(Closed {
                name: heard.name,
                ended,
                elapsed: heard.opened.elapsed(),
            });
        }));
        // A second panic out of a drop while unwinding aborts; the first is already on its way.
        if let (Err(panic), false) = (flushed.and(closed), unwinding) {
            panic::resume_unwind(panic);
        }
    }
}

impl<S: Reports> std::fmt::Debug for Scope<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scope")
            .field("heard", &self.heard.is_some())
            .field("interrupted", &self.call.latch.get())
            .finish_non_exhaustive()
    }
}

// An inner call's control, from `Scope::nest`: it interrupts as the outer call does, and hears the
// inner call's scopes as twins in the outer tree. It is also how an inlined call's root reports:
// as the outer scope, which goes on after it.
// With `ROOT`, it is the control `Scope::nest_inline` hands out: the inner root reports through a
// nest in the scope and opens no twin.
struct Nest<'n, S: Reports, const ROOT: bool = false> {
    scope: &'n Scope<'n, S>,
    // Whether the root it reports for has counted.
    counts: AtomicBool,
}

impl<'n, S: Reports, const ROOT: bool> Nest<'n, S, ROOT> {
    fn new(scope: &'n Scope<'n, S>) -> Self {
        let counts = AtomicBool::new(false);
        Self { scope, counts }
    }
}

impl<S: Reports, const ROOT: bool> Interrupt for Nest<'_, S, ROOT> {
    fn check(&self) -> ControlFlow<Interruption> {
        self.scope.latched()
    }
}

impl<I: Reports, S: Nests<I>, const ROOT: bool> Listen<I> for Nest<'_, S, ROOT> {
    fn open(&self, inner: &I) -> Opened<'_, I> {
        match ROOT && self.scope.reports() {
            true => Opened::With(Box::new(Nest::<S>::new(self.scope))),
            false => join(self.scope, inner),
        }
    }
    fn progress(&self, Progress { done, total, unit }: Progress) {
        if !self.counts.swap(true, Ordering::Relaxed) {
            self.scope.counts(Counted::new(total, unit, false));
        }
        self.scope.report(|_| done, total, unit);
    }
    fn converge(&self, convergence: Convergence) {
        self.scope.estimate(convergence);
    }
    fn hears(&self, level: Level) -> bool {
        self.scope.hears(S::event_level(level))
    }
    fn event(&self, level: Level, event: &I::Event) {
        self.scope.event(S::event_level(level), || S::event(event));
    }
}

// The inner scope `inner` as a scope inside `outer`, heard there if anything hears it.
fn join<'a, I: Reports, S: Nests<I>>(outer: &'a Scope<'_, S>, inner: &I) -> Opened<'a, I> {
    let Some(listener) = outer.listener() else {
        return Opened::Skip;
    };
    let scope = Scope::new(Some(listener), &S::scope(inner), outer.call, None);
    match scope.heard.is_some() {
        true => Opened::With(Box::new(Joined(scope))),
        false => Opened::Skip,
    }
}

// An inner scope's twin in the outer tree: what the inner scope reports is the twin's, which ends
// as the inner scope ended.
struct Joined<'j, S: Reports>(Scope<'j, S>);

impl<I: Reports, S: Nests<I>> Listen<I> for Joined<'_, S> {
    fn open(&self, inner: &I) -> Opened<'_, I> {
        join(&self.0, inner)
    }
    fn progress(&self, Progress { done, total, unit }: Progress) {
        self.0.report(|_| done, total, unit);
    }
    fn converge(&self, convergence: Convergence) {
        self.0.estimate(convergence);
    }
    fn hears(&self, level: Level) -> bool {
        self.0.hears(S::event_level(level))
    }
    fn event(&self, level: Level, event: &I::Event) {
        self.0.event(S::event_level(level), || S::event(event));
    }
    fn closed(&self, closed: Closed) {
        let _ = self.0.ended.set(closed.ended);
    }
}

/// State that several threads change and one at a time hands over, outside the lock: what it is
/// handed to may wait on rayon, which may run a task that changes the same state on this thread.
#[derive(Default)]
pub(crate) struct Relay<T>(Mutex<Relayed<T>>);

#[derive(Default)]
pub(crate) struct Relayed<T> {
    pub(crate) state: T,
    // Whether a thread is handing over; it takes what others change meanwhile.
    handing: bool,
}

impl<T> Relay<T> {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Relayed<T>> {
        lock(&self.0)
    }

    /// Changes the state, then gives what `take` finds in it until it finds nothing, unless another
    /// thread, or a caller further up this one, is at it already and will find the change. A panic
    /// in `give` resumes once nothing is left, as no one else gives what others left meanwhile.
    pub(crate) fn hand_over<V>(
        &self,
        change: impl FnOnce(&mut T),
        take: impl Fn(&mut T) -> Option<V>,
        give: impl Fn(V),
    ) {
        let mut relayed = self.lock();
        change(&mut relayed.state);
        if relayed.handing {
            return;
        }
        relayed.handing = true;
        let mut panicked = None;
        while let Some(value) = take(&mut relayed.state) {
            drop(relayed);
            if let Err(panic) = panic::catch_unwind(AssertUnwindSafe(|| give(value))) {
                panicked.get_or_insert(panic);
            }
            relayed = self.lock();
        }
        relayed.handing = false;
        drop(relayed);
        if let Some(panic) = panicked {
            panic::resume_unwind(panic);
        }
    }
}

/// A lock, read through a poisoned one: a panic elsewhere leaves counts and records as they were.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
