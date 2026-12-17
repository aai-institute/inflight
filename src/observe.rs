use std::ops::ControlFlow;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::controls::{Control, Interrupt};
use crate::log::Level;
use crate::{Halt, Interrupting, Interruption, Outcome};

/// An algorithm's scopes, and the events that happen inside them.
pub trait Reports: 'static {
    /// What happens inside a scope.
    type Event;
    /// The scope's name, the same for every scope of its kind, such as `"sweep"` for every
    /// `Sweep { block }`.
    fn name(&self) -> &'static str;

    /// How much of a log the scope's lines belong to; [`Level::Info`] unless the vocabulary says.
    fn level(&self) -> Level {
        Level::Info
    }
}

/// A vocabulary that reads another's scopes and events as its own; an event read as `None` is
/// dropped.
pub trait Within<I: Reports>: Reports {
    /// The inner scope as one of this vocabulary.
    fn scope(inner: &I) -> Self;
    /// The inner event as one of this vocabulary, if it is kept.
    fn event(inner: &I::Event) -> Option<Self::Event>;

    /// The level an inner event at `inner` has in this vocabulary; unchanged unless it says.
    fn level_of(inner: Level) -> Level {
        inner
    }
}

/// Every vocabulary reads itself unchanged.
impl<S: Reports + Clone> Within<S> for S
where
    S::Event: Clone,
{
    fn scope(inner: &S) -> S {
        inner.clone()
    }
    fn event(inner: &S::Event) -> Option<S::Event> {
        Some(inner.clone())
    }
}

/// How far a scope has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    /// Units of work done.
    pub done: u64,
    /// Units of work in all, when known.
    pub total: Option<u64>,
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
pub trait Listen<S: Reports>: Sync {
    /// What hears a scope that starts: the call's root, asked of the listener the caller passed,
    /// or a scope inside the one this listener hears.
    fn open(&self, _scope: &S) -> Opened<'_, S> {
        Opened::Same
    }

    /// The scope's latest progress.
    fn progress(&self, _progress: Progress) {}

    /// Something the algorithm reports.
    fn event(&self, _event: &S::Event) {}

    /// Whether it hears an event at `level`; asked before the event is built, so an event it does
    /// not hear costs one branch.
    fn hears(&self, _level: Level) -> bool {
        true
    }

    /// Something the algorithm reports at `level`; [`event`](Self::event) unless it says.
    fn event_at(&self, _level: Level, event: &S::Event) {
        self.event(event);
    }

    /// The scope ended; called once, last.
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
            fn event(&self, event: &S::Event) {
                (**self).event(event)
            }
            fn hears(&self, level: Level) -> bool {
                (**self).hears(level)
            }
            fn event_at(&self, level: Level, event: &S::Event) {
                (**self).event_at(level, event)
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
    fn event(&self, event: &S::Event) {
        self.0.event(event);
        self.1.event(event);
    }
    fn hears(&self, level: Level) -> bool {
        self.0.hears(level) || self.1.hears(level)
    }
    fn event_at(&self, level: Level, event: &S::Event) {
        if self.0.hears(level) {
            self.0.event_at(level, event);
        }
        if self.1.hears(level) {
            self.1.event_at(level, event);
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
    // Summed by `advance`, so reports from several threads stay in order.
    done: Mutex<u64>,
}

/// Runs `body` as one call named `root` under `control`; an error carrying an interruption makes
/// it [`Outcome::Interrupted`] with that reason, the call's own or one an inner call carried out
/// with `?`, and any other error wins.
///
/// # Errors
/// The body's error, if it carries no interruption.
pub fn try_run<S: Reports, R, E: Interrupting>(
    control: Control<'_, S>,
    root: S,
    body: impl FnOnce(&Scope<'_, S>) -> Result<R, E>,
) -> Result<Outcome<R>, E> {
    match call(control, root, body) {
        (Ok(result), _) => Ok(Outcome::Completed(result)),
        (Err(_), Some(reason)) => Ok(Outcome::Interrupted {
            reason,
            residue: (),
        }),
        (Err(error), None) => Err(error),
    }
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
    match call(control, root, body).0 {
        Ok(result) => Ok(Outcome::Completed(result)),
        Err(Halt::Interruption(reason)) => Ok(Outcome::Interrupted {
            reason,
            residue: (),
        }),
        Err(Halt::Own(error)) => Err(error),
    }
}

/// As [`try_run`], for a body whose only error is an interruption.
pub fn run<S: Reports, R>(
    control: Control<'_, S>,
    root: S,
    body: impl FnOnce(&Scope<'_, S>) -> Result<R, Interruption>,
) -> Outcome<R> {
    try_run(control, root, body).unwrap_or_else(|reason| Outcome::Interrupted {
        reason,
        residue: (),
    })
}

// The body's result, and the interruption its error carries, if any.
fn call<S: Reports, R, E: Interrupting>(
    control: Control<'_, S>,
    root: S,
    body: impl FnOnce(&Scope<'_, S>) -> Result<R, E>,
) -> (Result<R, E>, Option<Interruption>) {
    let call = Call {
        interrupt: control.interrupt(),
        latch: OnceLock::new(),
    };
    let scope = Scope::new(Some(control.listen()), &root, &call);
    let result = body(&scope);
    debug_assert!(
        result.is_err() || call.latch.get().is_none(),
        "a check returned Err({:?}), but the body returned Ok: propagate check()'s Err with `?`",
        call.latch.get()
    );
    let interrupted = scope.close(&result);
    (result, interrupted)
}

impl<'s, S: Reports> Scope<'s, S> {
    // `scope`, heard as `parent` decides.
    fn new(parent: Option<&'s (dyn Listen<S> + 's)>, scope: &S, call: &'s Call<'s>) -> Self {
        let listener = parent.and_then(|parent| match parent.open(scope) {
            Opened::Same => Some(Listener::Parents(parent)),
            Opened::Skip => None,
            Opened::With(child) => Some(Listener::Own(child)),
        });
        Scope {
            heard: listener.map(|listener| Heard {
                listener,
                opened: Instant::now(),
                name: scope.name(),
            }),
            call,
            ended: OnceLock::new(),
            done: Mutex::new(0),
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
        let child = Scope::new(self.listener(), &scope, self.call);
        let result = body(&child);
        child.close(&result);
        result
    }

    /// As [`within`](Self::within), for a part named `root` in vocabulary `I` that this one reads
    /// [`Within`]: its scopes join this tree, and its interruptions are this call's.
    ///
    /// # Errors
    /// `body`'s error.
    pub fn within_as<I: Reports, R, E: Interrupting>(
        &self,
        root: I,
        body: impl FnOnce(&Scope<'_, I>) -> Result<R, E>,
    ) -> Result<R, E>
    where
        S: Within<I>,
    {
        self.nest(|control| call(control, root, body).0)
    }

    /// Reports how far this scope got; a later `advance` adds to it.
    pub fn progress(&self, done: u64, total: Option<u64>) {
        self.report(|_| done, total);
    }

    /// Adds `by` units to this scope's progress and reports it, in order across threads.
    pub fn advance(&self, by: u64, total: Option<u64>) {
        self.report(|done| done + by, total);
    }

    // Under the lock, so reports reach the listener in the order they were counted.
    fn report(&self, next: impl FnOnce(u64) -> u64, total: Option<u64>) {
        let mut done = lock(&self.done);
        *done = next(*done);
        if let Some(listener) = self.listener() {
            listener.progress(Progress { done: *done, total });
        }
    }

    /// Reports the event `event` builds, building it only if something hears it.
    pub fn event(&self, event: impl FnOnce() -> S::Event) {
        self.event_at(Level::Info, event);
    }

    /// Reports the event `event` builds at `level`, building it only if something hears that
    /// level: below every listener's threshold, it costs one branch.
    pub fn event_at(&self, level: Level, event: impl FnOnce() -> S::Event) {
        if let Some(listener) = self.listener() {
            if listener.hears(level) {
                listener.event_at(level, &event());
            }
        }
    }

    /// Whether anything hears an event at `level` here: for a caller that would otherwise compute
    /// facts for several events.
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
        S: Within<I>,
    {
        let nest = Nest(self);
        body(Control::new(&nest, &nest))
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

    // Ends as `result` says, closing on drop: interrupted with the reason its error carries, the
    // one place a scope's end and a runner's outcome are decided, so the two always agree.
    fn close<R, E: Interrupting>(self, result: &Result<R, E>) -> Option<Interruption> {
        if let Some(&reason) = self.call.latch.get() {
            debug_assert_eq!(
                E::from(reason).interruption(),
                Some(reason),
                "Interrupting::interruption must find the interruption From<Interruption> wrapped"
            );
        }
        let interrupted = result.as_ref().err().and_then(Interrupting::interruption);
        let _ = self.ended.set(match (result, interrupted) {
            (Ok(_), _) => Ended::Completed,
            (Err(_), Some(reason)) => Ended::Interrupted(reason),
            (Err(_), None) => Ended::Failed,
        });
        interrupted
    }
}

impl<S: Reports> Drop for Scope<'_, S> {
    fn drop(&mut self) {
        let Some(heard) = &self.heard else {
            return;
        };
        let ended = match (self.ended.get(), thread::panicking(), self.call.latch.get()) {
            (Some(&ended), _, _) => ended,
            (None, true, _) => Ended::Unwound,
            (None, false, Some(&reason)) => Ended::Interrupted(reason),
            (None, false, None) => Ended::Failed,
        };
        let closed = Closed {
            name: heard.name,
            ended,
            elapsed: heard.opened.elapsed(),
        };
        let listener = heard.listener.get();
        // A second panic out of a drop while unwinding aborts; the first is already on its way.
        match thread::panicking() {
            true => drop(panic::catch_unwind(AssertUnwindSafe(|| {
                listener.closed(closed);
            }))),
            false => listener.closed(closed),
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
// inner call's scopes as twins in the outer tree.
struct Nest<'n, S: Reports>(&'n Scope<'n, S>);

impl<S: Reports> Interrupt for Nest<'_, S> {
    fn check(&self) -> ControlFlow<Interruption> {
        self.0.latched()
    }
}

impl<I: Reports, S: Within<I>> Listen<I> for Nest<'_, S> {
    fn open(&self, inner: &I) -> Opened<'_, I> {
        join(self.0, inner)
    }
}

// The inner scope `inner` as a scope inside `outer`, heard there if anything hears it.
fn join<'a, I: Reports, S: Within<I>>(outer: &'a Scope<'_, S>, inner: &I) -> Opened<'a, I> {
    let Some(listener) = outer.listener() else {
        return Opened::Skip;
    };
    let scope = Scope::new(Some(listener), &S::scope(inner), outer.call);
    match scope.heard.is_some() {
        true => Opened::With(Box::new(Joined(scope))),
        false => Opened::Skip,
    }
}

// An inner scope's twin in the outer tree, which ends as the inner one ended.
struct Joined<'j, S: Reports>(Scope<'j, S>);

impl<I: Reports, S: Within<I>> Listen<I> for Joined<'_, S> {
    fn open(&self, inner: &I) -> Opened<'_, I> {
        join(&self.0, inner)
    }
    fn progress(&self, progress: Progress) {
        self.0.progress(progress.done, progress.total);
    }
    fn event(&self, event: &I::Event) {
        self.event_at(Level::Info, event);
    }
    fn hears(&self, level: Level) -> bool {
        self.0.hears(<S as Within<I>>::level_of(level))
    }
    fn event_at(&self, level: Level, event: &I::Event) {
        if let Some(event) = S::event(event) {
            self.0.event_at(<S as Within<I>>::level_of(level), || event);
        }
    }
    fn closed(&self, closed: Closed) {
        let _ = self.0.ended.set(closed.ended);
    }
}

/// A lock, read through a poisoned one: a panic elsewhere leaves counts and records as they were.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
