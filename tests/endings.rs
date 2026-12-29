//! How scopes and calls end: completed, failed with the algorithm's own error, or interrupted,
//! and what an interrupted call hands back.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::thread;

use inflight::{
    run, run_fallible, try_run, Control, Ended, Flag, Halt, Interrupting, Interruption, Outcome,
    Scope, Sourced,
};
mod common;
use common::{Failure, Named, Recorder, CALL};

#[test]
fn a_scope_ends_as_its_body_returns() {
    let (recorder, outbox) = Recorder::<Named>::new();
    let flag = Flag::new();
    let outcome = try_run(Control::new(&flag, &recorder), CALL, |call| {
        assert_eq!(
            call.within(Named("failed"), |_| Err::<(), _>(Failure::Bad)),
            Err(Failure::Bad)
        );
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            call.within(Named("unwound"), |_| -> Result<(), Failure> {
                panic!("inside a scope")
            })
        }));
        assert!(unwound.is_err());
        flag.raise(Interruption::Requested);
        call.within(Named("interrupted"), |block| {
            block.check()?;
            Ok::<_, Failure>(())
        })
    });
    assert_eq!(outcome, Err(Failure::Interrupted(Interruption::Requested)));
    let record = outbox.record();
    let ends: Vec<_> = record.children.iter().map(|(_, r)| r.ended()).collect();
    assert_eq!(
        ends,
        [
            Some(Ended::Failed),
            Some(Ended::Unwound),
            Some(Ended::Interrupted(Interruption::Requested))
        ]
    );
    assert_eq!(
        record.ended(),
        Some(Ended::Interrupted(Interruption::Requested))
    );
}

#[test]
fn an_error_without_an_interruption_is_returned() {
    let outcome = try_run(Control::default(), CALL, |_: &Scope<'_, Named>| {
        Err::<(), _>(Failure::Bad)
    });
    assert_eq!(outcome, Err(Failure::Bad));
}

#[test]
fn a_parallel_blocks_own_error_survives_a_sibling_interruption() {
    let flag = Flag::new();
    let (recorder, outbox) = Recorder::<Named>::new();
    let result = try_run(Control::new(&flag, &recorder), CALL, |call| {
        thread::scope(|threads| {
            let a = threads.spawn(|| {
                call.within(Named("a"), |a| {
                    flag.raise(Interruption::Signal);
                    a.check().map_err(Failure::from)
                })
            });
            let a = a.join().unwrap();
            let b = threads.spawn(|| call.within(Named("b"), |_| Err::<(), _>(Failure::Bad)));
            let b = b.join().unwrap();
            b.and(a)
        })
    });
    assert_eq!(result, Err(Failure::Bad));
    let record = outbox.record();
    let ends: Vec<_> = record
        .children
        .iter()
        .map(|(Named(name), r)| (*name, r.ended()))
        .collect();
    assert_eq!(
        ends,
        [
            ("a", Some(Ended::Interrupted(Interruption::Signal))),
            ("b", Some(Ended::Failed)),
        ]
    );
    assert_eq!(record.ended(), Some(Ended::Failed));
}

// An outer algorithm's error wraps the inner part's, as any `?` does.
#[derive(Debug, PartialEq)]
enum Wrapped {
    Interrupted(Interruption),
    Inner(Failure),
}

impl From<Interruption> for Wrapped {
    fn from(reason: Interruption) -> Self {
        Self::Interrupted(reason)
    }
}

impl From<Failure> for Wrapped {
    fn from(error: Failure) -> Self {
        Self::Inner(error)
    }
}

impl Interrupting for Wrapped {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Self::Interrupted(reason) => Some(*reason),
            Self::Inner(error) => error.interruption(),
        }
    }
}

fn inner_part(scope: &Scope<'_, Named>) -> Result<(), Failure> {
    scope.check()?;
    Err(Failure::Bad)
}

#[test]
fn an_interruption_wrapped_by_an_outer_error_ends_the_call_interrupted() {
    let flag = Flag::new();
    flag.raise(Interruption::Requested);
    let result = try_run(
        Control::new(&flag, &()),
        CALL,
        |call| -> Result<(), Wrapped> { call.within(Named("part"), |part| Ok(inner_part(part)?)) },
    );
    assert_eq!(
        result,
        Err(Wrapped::Inner(Failure::Interrupted(
            Interruption::Requested
        )))
    );
}

#[derive(Debug, thiserror::Error)]
enum Inner {
    #[error("bad")]
    Bad,
    #[error("interrupted")]
    Interrupted(#[from] Interruption),
}

#[derive(Debug, thiserror::Error)]
enum Outer {
    #[error(transparent)]
    Inner(#[from] Inner),
    #[error("a part failed")]
    Part(#[source] Box<Outer>),
}

impl From<Interruption> for Outer {
    fn from(reason: Interruption) -> Self {
        Self::Inner(reason.into())
    }
}

impl Sourced for Outer {}

#[test]
fn a_sourced_error_finds_its_interruption_however_wrapped() {
    let reason = Interruption::Rule("budget");
    let part = |inner: Inner| Outer::Part(Box::new(inner.into()));
    assert_eq!(Outer::from(reason).interruption(), Some(reason));
    assert_eq!(part(reason.into()).interruption(), Some(reason));
    assert_eq!(part(Inner::Bad).interruption(), None);
}

// An error that records where the interruption hit.
#[derive(Debug, PartialEq)]
enum AtIteration {
    Interrupted {
        reason: Interruption,
        iteration: u64,
    },
}

impl From<Interruption> for AtIteration {
    fn from(reason: Interruption) -> Self {
        Self::Interrupted {
            reason,
            iteration: 0,
        }
    }
}

impl Interrupting for AtIteration {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Self::Interrupted { reason, .. } => Some(*reason),
        }
    }
}

#[test]
fn an_interruption_with_context_ends_the_call_interrupted() {
    let flag = Flag::new();
    let result = try_run(
        Control::new(&flag, &()),
        CALL,
        |call| -> Result<(), AtIteration> {
            (1..5).try_for_each(|iteration| {
                if iteration == 3 {
                    flag.raise(Interruption::Requested);
                }
                call.check()
                    .map_err(|reason| AtIteration::Interrupted { reason, iteration })
            })
        },
    );
    assert_eq!(
        result,
        Err(AtIteration::Interrupted {
            reason: Interruption::Requested,
            iteration: 3
        })
    );
}

// The algorithm's own error: no interruption variant anywhere in it.
#[derive(Debug, PartialEq)]
enum Singular {
    At(usize),
}

impl From<Singular> for Halt<Singular> {
    fn from(error: Singular) -> Self {
        Self::Own(error)
    }
}

fn pivot(k: usize) -> Result<(), Singular> {
    match k {
        3 => Err(Singular::At(k)),
        _ => Ok(()),
    }
}

fn eliminate(call: &Scope<'_, Named>, n: usize) -> Result<usize, Halt<Singular>> {
    for k in 0..n {
        call.check()?;
        pivot(k)?;
    }
    Ok(n)
}

#[test]
fn only_the_algorithms_own_error_comes_out() {
    assert_eq!(
        run_fallible(Control::default(), CALL, |call| eliminate(call, 3)),
        Ok(Outcome::Completed(3))
    );
    assert_eq!(
        run_fallible(Control::default(), CALL, |call| eliminate(call, 5)),
        Err(Singular::At(3))
    );
    let flag = Flag::new();
    flag.raise(Interruption::Requested);
    assert_eq!(
        run_fallible(Control::new(&flag, &()), CALL, |call| eliminate(call, 5)),
        Ok(Outcome::Interrupted {
            reason: Interruption::Requested,
            residue: ()
        })
    );
}

#[test]
fn the_own_error_wins_over_an_interruption_already_latched() {
    let flag = Flag::new();
    let result = run_fallible(
        Control::new(&flag, &()),
        CALL,
        |call: &Scope<'_, Named>| -> Result<(), _> {
            flag.raise(Interruption::Requested);
            let _ = call.check();
            Err(Halt::Own(Singular::At(0)))
        },
    );
    assert_eq!(result, Err(Singular::At(0)));
}

// A solver whose iterate lives outside the call hands it back on an interruption.
fn halve(x: &mut f64, flag: &Flag, control: Control<'_, Named>) -> Outcome<f64, f64> {
    let mut halved = *x;
    let outcome = run(control, CALL, |call| {
        for k in 0..4 {
            if k == 2 {
                flag.raise(Interruption::Requested);
            }
            call.check()?;
            halved /= 2.0;
        }
        Ok(())
    });
    *x = halved;
    outcome.holding(halved)
}

#[test]
fn an_interrupted_call_holding_its_state_resumes_from_its_residue() {
    let (mut x, flag) = (16.0, Flag::new());
    assert_eq!(
        halve(&mut x, &flag, Control::new(&flag, &())),
        Outcome::Interrupted {
            reason: Interruption::Requested,
            residue: 4.0
        },
        "two halvings ran before the check that saw the flag"
    );
    assert_eq!(
        halve(&mut x, &Flag::new(), Control::default()),
        Outcome::Completed(0.25)
    );
}

#[test]
fn an_outcome_maps_and_yields_only_a_completed_result() {
    let interrupted = Outcome::<u64, &str>::Interrupted {
        reason: Interruption::Requested,
        residue: "half",
    };
    assert_eq!(
        Outcome::<u64, &str>::Completed(2).map(|n| n * 10),
        Outcome::Completed(20)
    );
    assert_eq!(
        interrupted.clone().map(|n| n * 10),
        Outcome::Interrupted {
            reason: Interruption::Requested,
            residue: "half"
        },
        "an interruption and its residue pass through"
    );
    assert_eq!(Outcome::<u64, &str>::Completed(2).completed(), Some(2));
    assert_eq!(interrupted.completed(), None);
}

#[test]
fn a_halt_maps_only_the_own_error() {
    let at = |Singular::At(k)| k;
    assert_eq!(Halt::Own(Singular::At(1)).map(at), Halt::Own(1));
    assert_eq!(
        Halt::<Singular>::Interruption(Interruption::Signal).map(at),
        Halt::Interruption(Interruption::Signal)
    );
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "propagate check()'s Err")]
fn a_swallowed_interruption_is_caught_in_debug_builds() {
    let flag = Flag::new();
    flag.raise(Interruption::Requested);
    let _ = try_run(Control::new(&flag, &()), CALL, |call: &Scope<'_, Named>| {
        let _ = call.check();
        Ok::<_, Failure>("half-built")
    });
}

// Its `From<Interruption>` and `interruption()` disagree: the call's interruption would surface,
// silently, as the algorithm's own error.
#[derive(Debug)]
enum Lossy {
    Own,
}

impl From<Interruption> for Lossy {
    fn from(_: Interruption) -> Self {
        Lossy::Own
    }
}

impl Interrupting for Lossy {
    fn interruption(&self) -> Option<Interruption> {
        None
    }
}

#[test]
#[cfg_attr(debug_assertions, should_panic(expected = "Interrupting"))]
fn an_error_that_loses_the_interruption_is_caught_in_a_call_that_completes() {
    let result: Result<(), Lossy> =
        try_run(Control::default(), CALL, |_: &Scope<'_, Named>| Ok(()));
    assert!(result.is_ok());
}
