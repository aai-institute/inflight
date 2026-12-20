use std::ops::ControlFlow;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::observe::{try_run, Listen, Reports, Scope};
use crate::{Interrupting, Interruption, Outcome};

/// Decides, at a call's safe points, whether to interrupt it; it never hears what the call
/// reports.
pub trait Interrupt: Sync {
    /// Asked at each safe point; `Break` interrupts the call there.
    fn check(&self) -> ControlFlow<Interruption>;
}

/// Never interrupts.
impl Interrupt for () {
    fn check(&self) -> ControlFlow<Interruption> {
        ControlFlow::Continue(())
    }
}

/// Either interrupts; the first is asked first.
impl<A: Interrupt, B: Interrupt> Interrupt for (A, B) {
    fn check(&self) -> ControlFlow<Interruption> {
        self.0.check()?;
        self.1.check()
    }
}

macro_rules! forwards {
    ($($wrapper:ty),*) => {$(
        impl<I: Interrupt + ?Sized> Interrupt for $wrapper {
            fn check(&self) -> ControlFlow<Interruption> {
                (**self).check()
            }
        }
    )*};
}

forwards!(&I, Box<I>);

/// Raised from outside the call; the first reason sticks.
#[derive(Debug, Default)]
pub struct Flag(OnceLock<Interruption>);

impl Flag {
    /// Not raised.
    #[must_use]
    pub const fn new() -> Self {
        Self(OnceLock::new())
    }

    /// Interrupts every later check with `reason`, unless an earlier one was raised.
    pub fn raise(&self, reason: Interruption) {
        let _ = self.0.set(reason);
    }
}

impl Interrupt for Flag {
    fn check(&self) -> ControlFlow<Interruption> {
        match self.0.get() {
            Some(&reason) => ControlFlow::Break(reason),
            None => ControlFlow::Continue(()),
        }
    }
}

/// Interrupts once its instant has passed.
///
/// Each check reads the clock, about 15–20 ns: give each check a microsecond of work or more (`guides/instrumenting.md`, §7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deadline(Option<Instant>);

impl Deadline {
    /// Never runs out.
    #[cfg(feature = "pyo3")]
    pub(crate) const NEVER: Self = Self(None);

    /// At `instant`.
    #[must_use]
    pub const fn at(instant: Instant) -> Self {
        Self(Some(instant))
    }

    /// `budget` from now; a budget past what `Instant` holds never runs out.
    #[must_use]
    pub fn after(budget: Duration) -> Self {
        Self(Instant::now().checked_add(budget))
    }
}

impl Interrupt for Deadline {
    fn check(&self) -> ControlFlow<Interruption> {
        match self.0 {
            Some(instant) if Instant::now() >= instant => {
                ControlFlow::Break(Interruption::Deadline)
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

/// What a caller builds and lends an instrumented call: the tokens that may interrupt it and the
/// listeners that hear it, which can never interrupt it. [`Control::new`] has neither; each
/// [`interruptible_by`](Self::interruptible_by) and [`observed_by`](Self::observed_by) adds one,
/// owned or borrowed. A call takes it as `&control`, which reads as a [`ControlRef`].
///
/// ```
/// use inflight::{Control, Flag, Timings};
///
/// let (cancel, timings) = (Flag::new(), Timings::new());
/// let control = Control::new().interruptible_by(&cancel).observed_by(&timings);
/// # #[derive(Clone, Copy)] struct Step;
/// # impl inflight::Reports for Step { type Event = (); fn name(&self) -> &'static str { "step" } }
/// let outcome = control.run(Step, |scope| scope.check());
/// assert!(outcome.is_ok());
/// ```
#[derive(Clone, Copy, Default)]
pub struct Control<I = (), L = ()> {
    interrupt: I,
    listen: L,
}

impl Control {
    /// Neither interrupted nor heard.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            interrupt: (),
            listen: (),
        }
    }
}

impl<I, L> Control<I, L> {
    /// Heard by `listener` too, after the ones it has.
    #[must_use]
    pub fn observed_by<A>(self, listener: A) -> Control<I, (L, A)> {
        Control {
            interrupt: self.interrupt,
            listen: (self.listen, listener),
        }
    }

    /// Interrupted by `token` too, asked after the ones it has.
    #[must_use]
    pub fn interruptible_by<A: Interrupt>(self, token: A) -> Control<(I, A), L> {
        Control {
            interrupt: (self.interrupt, token),
            listen: self.listen,
        }
    }
}

impl<I: Interrupt, L> Control<I, L> {
    /// Runs `body` as one call named `root` under this control, as [`try_run`] does.
    ///
    /// # Errors
    /// The body's error, if it carries no interruption.
    pub fn run<S: Reports, R, E: Interrupting>(
        &self,
        root: S,
        body: impl FnOnce(&Scope<'_, S>) -> Result<R, E>,
    ) -> Result<Outcome<R>, E>
    where
        L: Listen<S>,
    {
        try_run(self, root, body)
    }
}

impl<I, L> std::fmt::Debug for Control<I, L> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Control").finish_non_exhaustive()
    }
}

impl<'c, S: Reports, I: Interrupt, L: Listen<S>> From<&'c Control<I, L>> for ControlRef<'c, S> {
    fn from(control: &'c Control<I, L>) -> Self {
        Self::new(&control.interrupt, &control.listen)
    }
}

/// A [`Control`] as an instrumented call holds it: borrowed, and of one vocabulary. An entry
/// point takes `impl Into<ControlRef<'c, S>>`, so a caller passes `&control`; the default is
/// neither interrupted nor heard.
pub struct ControlRef<'c, S: Reports> {
    interrupt: &'c (dyn Interrupt + 'c),
    listen: &'c (dyn Listen<S> + 'c),
}

impl<'c, S: Reports> ControlRef<'c, S> {
    /// Interrupted by `interrupt`, heard by `listen`; pass `&()` for either to have none.
    #[must_use]
    pub const fn new(
        interrupt: &'c (dyn Interrupt + 'c),
        listen: &'c (dyn Listen<S> + 'c),
    ) -> Self {
        Self { interrupt, listen }
    }

    /// Heard by `listen`, never interrupted.
    #[must_use]
    pub const fn listening(listen: &'c (dyn Listen<S> + 'c)) -> Self {
        Self::new(&(), listen)
    }

    /// What may interrupt the call, to pair with a token of the caller's own for an inner call.
    #[must_use]
    pub const fn interrupt(&self) -> &'c (dyn Interrupt + 'c) {
        self.interrupt
    }

    /// What hears the call.
    #[must_use]
    pub const fn listen(&self) -> &'c (dyn Listen<S> + 'c) {
        self.listen
    }

    /// A control heard by `listener` too: for a call that adds a listener of its own to the
    /// control it was handed.
    #[must_use]
    pub fn observed_by<A: Listen<S>>(
        self,
        listener: A,
    ) -> Control<&'c (dyn Interrupt + 'c), (&'c (dyn Listen<S> + 'c), A)> {
        Control {
            interrupt: self.interrupt,
            listen: (self.listen, listener),
        }
    }

    /// A control interrupted by `token` too: for a call that adds a token of its own.
    #[must_use]
    pub fn interruptible_by<A: Interrupt>(
        self,
        token: A,
    ) -> Control<(&'c (dyn Interrupt + 'c), A), &'c (dyn Listen<S> + 'c)> {
        Control {
            interrupt: (self.interrupt, token),
            listen: self.listen,
        }
    }

    /// Runs `body` as one call named `root` under this control, as [`try_run`] does.
    ///
    /// # Errors
    /// The body's error, if it carries no interruption.
    pub fn run<R, E: Interrupting>(
        self,
        root: S,
        body: impl FnOnce(&Scope<'_, S>) -> Result<R, E>,
    ) -> Result<Outcome<R>, E> {
        try_run(self, root, body)
    }
}

impl<S: Reports> Default for ControlRef<'_, S> {
    fn default() -> Self {
        Self::new(&(), &())
    }
}

impl<S: Reports> Clone for ControlRef<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: Reports> Copy for ControlRef<'_, S> {}

impl<S: Reports> std::fmt::Debug for ControlRef<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlRef").finish_non_exhaustive()
    }
}
