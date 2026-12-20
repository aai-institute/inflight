//! Ready-made listeners, and a rule that interrupts on what it hears.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use crate::controls::{Flag, Interrupt};
use crate::observe::{lock, Closed, Level, Listen, Reports};
use crate::Interruption;

/// The time spent in each kind of scope, summed per [`Reports::name`]; scopes that run at once
/// each add their own time, so a sum may exceed the call's.
#[derive(Debug, Default)]
pub struct Timings(Mutex<BTreeMap<&'static str, Duration>>);

impl Timings {
    /// Nothing timed yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Each name with a scope that ended, and the summed time of those scopes.
    pub fn totals(&self) -> BTreeMap<&'static str, Duration> {
        lock(&self.0).clone()
    }
}

impl<S: Reports> Listen<S> for Timings {
    fn closed(&self, closed: Closed) {
        *lock(&self.0).entry(closed.name).or_default() += closed.elapsed;
    }
}

/// The events `pick` keeps, as it maps them, in the order they arrived; events of scopes that run
/// at once interleave.
pub struct Collect<T, F> {
    pick: F,
    kept: Mutex<Vec<T>>,
}

impl<T, F> Collect<T, F> {
    /// Keeps what `pick` returns for each event.
    pub const fn new(pick: F) -> Self {
        Self {
            pick,
            kept: Mutex::new(Vec::new()),
        }
    }

    /// What it kept.
    pub fn into_inner(self) -> Vec<T> {
        self.kept
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl<S: Reports, T: Send, F: Fn(&S::Event) -> Option<T> + Sync> Listen<S> for Collect<T, F> {
    fn hears(&self, _level: Level) -> bool {
        true
    }
    fn event(&self, _level: Level, event: &S::Event) {
        if let Some(kept) = (self.pick)(event) {
            lock(&self.kept).push(kept);
        }
    }
}

impl<T, F> std::fmt::Debug for Collect<T, F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Collect")
            .field("kept", &lock(&self.kept).len())
            .finish_non_exhaustive()
    }
}

/// A caller's rule on what a call reports: it listens, and once `decide` says yes to an event,
/// interrupts the call at its next safe point with [`Interruption::Rule`] by its name. Pass it as
/// both halves of the [`Control`](crate::Control): `Control::new(&rule, &rule)`.
pub struct Rule<F> {
    name: &'static str,
    decide: F,
    flag: Flag,
}

impl<F> Rule<F> {
    /// Interrupts once `decide` says yes to an event.
    pub const fn new(name: &'static str, decide: F) -> Self {
        Self {
            name,
            decide,
            flag: Flag::new(),
        }
    }

    /// The interruption it raises, for a caller to tell it from a cancel.
    #[must_use]
    pub const fn interruption(&self) -> Interruption {
        Interruption::Rule(self.name)
    }
}

impl<S: Reports, F: Fn(&S::Event) -> bool + Sync> Listen<S> for Rule<F> {
    fn hears(&self, _level: Level) -> bool {
        true
    }
    fn event(&self, _level: Level, event: &S::Event) {
        if self.flag.check().is_continue() && (self.decide)(event) {
            self.flag.raise(self.interruption());
        }
    }
}

impl<F: Sync> Interrupt for Rule<F> {
    fn check(&self) -> ControlFlow<Interruption> {
        self.flag.check()
    }
}

impl<F> std::fmt::Debug for Rule<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rule")
            .field("name", &self.name)
            .field("raised", &self.flag)
            .finish_non_exhaustive()
    }
}
