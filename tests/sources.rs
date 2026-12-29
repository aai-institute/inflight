//! Which errors `Interrupting` reads right by itself, and which it catches losing an interruption.
//! Prototype of #152: each error is written as a library would, by hand or as thiserror expands it.

use std::error::Error;
use std::fmt;

use inflight::{try_run, Control, Deadline, Ended, Flag, Halt, Interrupting, Interruption, Scope};
mod common;
use common::{Named, Recorder, CALL};

macro_rules! displays {
    ($($error:ty),*) => {$(
        impl fmt::Display for $error {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{self:?}")
            }
        }
    )*};
}

macro_rules! from {
    ($($error:ident::$variant:ident($inner:ty)),*) => {$(
        impl From<$inner> for $error {
            fn from(inner: $inner) -> Self {
                Self::$variant(inner)
            }
        }
    )*};
}

// `#[error("..")] Interrupted(#[from] Interruption)`.
#[derive(Debug, PartialEq)]
enum Direct {
    Bad,
    Interrupted(Interruption),
}

// `#[error(transparent)] Inner(#[from] Direct)`: its source is the inner error's.
#[derive(Debug, PartialEq)]
enum Transparent {
    Inner(Direct),
}

// `#[error("outer")] Inner(#[from] Direct)`: its source is the inner error.
#[derive(Debug, PartialEq)]
enum Message {
    Inner(Transparent),
}

// `#[error(transparent)] Interrupted(#[from] Interruption)`: its source is the interruption's: none.
#[derive(Debug)]
enum TransparentLeaf {
    Interrupted(Interruption),
}

// `#[error("interrupted by {0}")] Interrupted(Interruption)`, the `From` by hand: no source.
#[derive(Debug)]
#[allow(dead_code)]
enum NoSource {
    Interrupted(Interruption),
}

displays!(Direct, Transparent, Message, TransparentLeaf, NoSource);
from!(
    Direct::Interrupted(Interruption),
    Transparent::Inner(Direct),
    Message::Inner(Transparent),
    TransparentLeaf::Interrupted(Interruption),
    NoSource::Interrupted(Interruption)
);

impl Error for Direct {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Bad => None,
            Self::Interrupted(reason) => Some(reason),
        }
    }
}

impl Error for Transparent {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        let Self::Inner(error) = self;
        error.source()
    }
}

impl Error for Message {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        let Self::Inner(error) = self;
        Some(error)
    }
}

impl Error for TransparentLeaf {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        let Self::Interrupted(reason) = self;
        reason.source()
    }
}

impl Error for NoSource {}

impl From<Interruption> for Transparent {
    fn from(reason: Interruption) -> Self {
        Direct::from(reason).into()
    }
}

impl From<Interruption> for Message {
    fn from(reason: Interruption) -> Self {
        Transparent::from(reason).into()
    }
}

#[test]
fn an_interruption_is_found_through_every_kind_of_wrapping() {
    for reason in [
        Interruption::Signal,
        Interruption::Deadline,
        Interruption::Requested,
        Interruption::Rule("budget"),
    ] {
        assert_eq!(reason.interruption(), Some(reason));
        assert_eq!(Direct::from(reason).interruption(), Some(reason));
        assert_eq!(Transparent::from(reason).interruption(), Some(reason));
        assert_eq!(Message::from(reason).interruption(), Some(reason));
        assert_eq!(Halt::<Direct>::from(reason).interruption(), Some(reason));
    }
}

#[test]
fn a_failure_carries_no_interruption_through_any_wrapping() {
    assert_eq!(Direct::Bad.interruption(), None);
    assert_eq!(Transparent::Inner(Direct::Bad).interruption(), None);
    let wrapped = Message::Inner(Transparent::Inner(Direct::Bad));
    assert_eq!(wrapped.interruption(), None);
}

/// Completes without a check: no test of an interruption is needed to see a type that loses one.
fn completes<E: Interrupting>() {
    let done: Result<(), E> = try_run(Control::default(), CALL, |_: &Scope<'_, Named>| Ok(()));
    assert!(done.is_ok());
}

#[test]
fn errors_that_give_their_interruption_complete() {
    completes::<Direct>();
    completes::<Transparent>();
    completes::<Message>();
    completes::<Halt<Direct>>();
    completes::<Interruption>();
}

#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "NoSource loses its interruption")
)]
fn an_interruption_that_is_no_source_is_caught_in_a_call_that_completes() {
    completes::<NoSource>();
}

#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "TransparentLeaf loses its interruption")
)]
fn a_transparent_interruption_is_caught_in_a_call_that_completes() {
    completes::<TransparentLeaf>();
}

// An inner call under a deadline of its own, whose end the outer algorithm reports as its failure.
#[derive(Debug, PartialEq)]
enum Outer {
    Interrupted(Interruption),
    InnerGaveUp(Direct),
}

displays!(Outer);
from!(Outer::Interrupted(Interruption));

impl Error for Outer {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Interrupted(reason) => Some(reason),
            Self::InnerGaveUp(error) => Some(error),
        }
    }
}

#[test]
fn an_inner_calls_own_deadline_given_as_a_source_reads_as_an_interruption() {
    let (recorder, outbox) = Recorder::<Named>::new();
    let result = try_run(Control::listening(&recorder), CALL, |_| {
        let own = Deadline::after(std::time::Duration::ZERO);
        let inner = try_run(Control::new(&own, &()), CALL, |call: &Scope<'_, Named>| {
            call.check()?;
            Ok::<(), Direct>(())
        });
        inner.map_err(Outer::InnerGaveUp)
    });
    assert!(matches!(result, Err(Outer::InnerGaveUp(_))));
    // Nothing interrupted the outer call, and no impl of its own can say so.
    assert_eq!(
        outbox.record().ended(),
        Some(Ended::Interrupted(Interruption::Deadline))
    );
}

#[test]
fn a_wrapped_interruption_ends_its_call_interrupted() {
    let (recorder, outbox) = Recorder::<Named>::new();
    let flag = Flag::new();
    flag.raise(Interruption::Requested);
    let result: Result<(), Message> = try_run(Control::new(&flag, &recorder), CALL, |call| {
        call.check()?;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(
        outbox.record().ended(),
        Some(Ended::Interrupted(Interruption::Requested))
    );
}
