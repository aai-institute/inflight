use std::ops::ControlFlow;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::observe::{Listen, Reports};
use crate::Interruption;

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
/// Each check reads the clock, about 15–20 ns: give each check some work (see the guide
/// `how_to::instrument_an_algorithm`).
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

/// What a caller hands an instrumented call: the tokens that may interrupt it and the listeners
/// that hear it, which can never interrupt it. The default does neither.
pub struct Control<'c, S: Reports> {
    interrupt: &'c (dyn Interrupt + 'c),
    listen: &'c (dyn Listen<S> + 'c),
}

impl<'c, S: Reports> Control<'c, S> {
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
}

impl<S: Reports> Default for Control<'_, S> {
    fn default() -> Self {
        Self::new(&(), &())
    }
}

impl<S: Reports> Clone for Control<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: Reports> Copy for Control<'_, S> {}

impl<S: Reports> std::fmt::Debug for Control<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Control").finish_non_exhaustive()
    }
}
