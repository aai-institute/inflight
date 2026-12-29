//! Primitives for numerical libraries: interrupt a running computation at the safe points it
//! chooses and learn why it ended, hear what it reports, run parallel work whose results do not
//! depend on the thread count, and take blocks of columns from any matrix library in packs whose
//! results do not depend on the columns they ride with.
//!
//! A library takes a [`Control`] and checks it where it can safely stop; the caller decides what
//! may interrupt the call and what listens to it:
//!
//! ```
//! use inflight::{run, Control, Deadline, Outcome, Reports};
//! use std::time::Duration;
//!
//! // The library names its call, and checks at its safe points.
//! struct Sum;
//!
//! impl Reports for Sum {
//!     type Event = std::convert::Infallible;
//!     fn name(&self) -> &'static str {
//!         "sum"
//!     }
//! }
//!
//! fn sum(xs: &[f64], control: Control<'_, Sum>) -> Outcome<f64> {
//!     run(control, Sum, |call| {
//!         let mut total = 0.0;
//!         for chunk in xs.chunks(4096) {
//!             total += chunk.iter().sum::<f64>();
//!             call.check()?;
//!         }
//!         Ok(total)
//!     })
//! }
//!
//! // The caller gives it a minute.
//! let deadline = Deadline::after(Duration::from_secs(60));
//! match sum(&[1.0; 10_000], Control::new(&deadline, &())) {
//!     Outcome::Completed(total) => assert_eq!(total, 10_000.0),
//!     Outcome::Interrupted { reason, .. } => println!("interrupted: {reason}"),
//! }
//! ```
//!
//! # Where to go
//!
//! - [`guide`] shows how to instrument an algorithm, listen to one, and get single tasks done, and
//!   explains why inflight works as it does.
//! - The items below are the reference: [`Control`] and [`Interrupt`] for interrupting, [`Scope`]
//!   and [`Listen`] for reporting and hearing.
//!
//! # Features
//!
//! None is on by default.
//!
//! | Feature | Adds |
//! |---|---|
//! | `rayon` | `parallel`: loops, sums and grouping whose results do not depend on the thread count |
//! | `pack` | `pack`: kernels on blocks of columns, whatever library holds them |
//! | `faer`, `ndarray`, `nalgebra` | that library's matrices as blocks for `pack` |
//! | `pyo3` | `interruptible`, `Limits` and `logged`, for calls from Python |
//! | `tracing` | `log::Spans`: a call as `tracing` spans and events |
//! | `testing` | checks that a result depends on neither the pool nor the pack, for your tests |

#![deny(missing_docs)]

mod controls;
// Documentation alone: rustdoc builds it, for docs.rs and for its doctests.
#[cfg(doc)]
pub mod guide;
mod listeners;
pub mod log;
mod observe;
#[cfg(feature = "pack")]
pub mod pack;
#[cfg(feature = "rayon")]
pub mod parallel;
#[cfg(feature = "pyo3")]
mod python;
mod tally;

pub use controls::{Control, Deadline, Flag, Interrupt};
pub use listeners::{Collect, Rule, Timings};
pub use observe::{
    hear, run, run_fallible, try_run, Closed, Convergence, Ended, Level, Listen, Nests, Opened,
    Part, Progress, Reports, Scope, Target, Work,
};
#[cfg(feature = "pyo3")]
pub use python::{
    interruptible, interruptible_with, logged, logged_here, name_trace_level, Limits,
};
pub use tally::{Count, Polled, Tally};

/// Why a call was interrupted.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Interruption {
    /// An OS signal, such as Ctrl-C.
    Signal,
    /// A time budget ran out.
    Deadline,
    /// The caller asked for it.
    Requested,
    /// A caller's rule on what the call reports, by its name, such as a [`Rule`].
    Rule(&'static str),
}

/// Its cause, as an error message names it: "interrupted by a signal".
impl std::fmt::Display for Interruption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Signal => f.write_str("a signal"),
            Self::Deadline => f.write_str("its deadline"),
            Self::Requested => f.write_str("the caller"),
            Self::Rule(name) => write!(f, "the rule {name}"),
        }
    }
}

/// The source by which [`Sourced`] errors are known to be interruptions.
impl std::error::Error for Interruption {}

/// An error that is either a call's interruption or the algorithm's own.
///
/// A standard error that gives its interruption as its [`source`](std::error::Error::source) needs
/// only `impl Sourced for MyError {}` (see [`Sourced`]); any other writes the method. The two
/// conversions must agree, `E::from(reason).interruption() == Some(reason)`: debug builds panic on
/// a type that loses its interruption as the first scope it ends closes, interrupted or not.
pub trait Interrupting: From<Interruption> {
    /// The interruption this error carries, however wrapped; `None` for the algorithm's own error.
    fn interruption(&self) -> Option<Interruption>;
}

/// A standard error whose interruption is found by itself: the first [`Interruption`] among the
/// error and its [`source`](std::error::Error::source)s, however deep.
///
/// With thiserror, `Interrupted(#[from] Interruption)` is such a source; under
/// `#[error(transparent)]` it is not, as the error then gives the interruption's own source: none.
pub trait Sourced: std::error::Error + From<Interruption> + 'static {}

impl Sourced for Interruption {}

impl<E: Sourced> Interrupting for E {
    fn interruption(&self) -> Option<Interruption> {
        let first: &(dyn std::error::Error + 'static) = self;
        std::iter::successors(Some(first), |error| error.source())
            .find_map(|error| error.downcast_ref().copied())
    }
}

/// The call's interruption, or the algorithm's own error, which then needs no interruption of its
/// own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Halt<E> {
    /// The call was interrupted.
    Interruption(Interruption),
    /// The algorithm failed.
    Own(E),
}

impl<E> Halt<E> {
    /// The own error mapped by `f`; an interruption passes through.
    pub fn map<F>(self, f: impl FnOnce(E) -> F) -> Halt<F> {
        match self {
            Self::Interruption(reason) => Halt::Interruption(reason),
            Self::Own(error) => Halt::Own(f(error)),
        }
    }
}

impl<E> From<Interruption> for Halt<E> {
    fn from(reason: Interruption) -> Self {
        Self::Interruption(reason)
    }
}

impl<E> Interrupting for Halt<E> {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Self::Interruption(reason) => Some(*reason),
            Self::Own(_) => None,
        }
    }
}

/// What a call that may be interrupted returns.
#[must_use = "the call may have been interrupted"]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome<R, S = ()> {
    /// Ran to the end.
    Completed(R),
    /// Ended at a safe point.
    Interrupted {
        /// The first interruption the call saw.
        reason: Interruption,
        /// What the call leaves behind for its caller.
        residue: S,
    },
}

impl<R, S> Outcome<R, S> {
    /// The result, if the call ran to the end.
    pub fn completed(self) -> Option<R> {
        match self {
            Self::Completed(result) => Some(result),
            Self::Interrupted { .. } => None,
        }
    }

    /// The result mapped by `f`; an interruption and its residue pass through.
    pub fn map<T>(self, f: impl FnOnce(R) -> T) -> Outcome<T, S> {
        match self {
            Self::Completed(result) => Outcome::Completed(f(result)),
            Self::Interrupted { reason, residue } => Outcome::Interrupted { reason, residue },
        }
    }
}

impl<R> Outcome<R> {
    /// The result, so that `?` carries an inner call's interruption out.
    ///
    /// # Errors
    /// The interruption, if the call was interrupted.
    pub fn into_result(self) -> Result<R, Interruption> {
        match self {
            Self::Completed(result) => Ok(result),
            Self::Interrupted { reason, .. } => Err(reason),
        }
    }
}

impl Outcome<()> {
    /// `state` as the result, or as the residue an interrupted call resumes from.
    pub const fn holding<T>(self, state: T) -> Outcome<T, T> {
        match self {
            Self::Completed(()) => Outcome::Completed(state),
            Self::Interrupted { reason, .. } => Outcome::Interrupted {
                reason,
                residue: state,
            },
        }
    }
}
