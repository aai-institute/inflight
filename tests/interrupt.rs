//! Interruption tokens, and how often a call asks them.

use std::ops::ControlFlow;
use std::time::Duration;

use inflight::{run, ControlRef, Deadline, Flag, Interrupt, Interruption, Level, Outcome, Reports};
mod common;
use common::{CountsChecks, Named, Recorder, CALL};

#[test]
fn a_flag_keeps_its_first_reason() {
    let flag = Flag::new();
    assert_eq!(flag.check(), ControlFlow::Continue(()));
    flag.raise(Interruption::Signal);
    flag.raise(Interruption::Requested);
    assert_eq!(flag.check(), ControlFlow::Break(Interruption::Signal));
}

#[test]
fn an_unrepresentable_budget_never_runs_out() {
    assert_eq!(
        Deadline::after(Duration::MAX).check(),
        ControlFlow::Continue(())
    );
    assert_eq!(
        Deadline::after(Duration::ZERO).check(),
        ControlFlow::Break(Interruption::Deadline)
    );
}

// A library that reports nothing still names its call.
#[derive(Clone, Copy, Debug)]
struct Sum;

impl Reports for Sum {
    type Event = ();
    fn name(&self) -> &'static str {
        "sum"
    }
}

fn sum(xs: &[f64], control: ControlRef<'_, Sum>) -> Outcome<f64> {
    run(control, Sum, |call| {
        let mut total = 0.0;
        for (k, x) in xs.iter().enumerate() {
            call.check()?;
            call.progress(k as u64 + 1, Some(xs.len() as u64));
            total += x;
        }
        Ok(total)
    })
}

#[test]
fn a_check_only_library_takes_any_control() {
    assert_eq!(
        sum(&[1.0, 2.0], ControlRef::default()),
        Outcome::Completed(3.0)
    );
    let flag = Flag::new();
    flag.raise(Interruption::Requested);
    assert_eq!(
        sum(
            &[1.0],
            ControlRef::new(&(&flag, Deadline::after(Duration::MAX)), &())
        ),
        Outcome::Interrupted {
            reason: Interruption::Requested,
            residue: ()
        }
    );
}

#[test]
fn a_pair_asks_the_first_first_and_both_hear() {
    let ((left, left_out), (right, right_out)) =
        (Recorder::<Named>::new(), Recorder::<Named>::new());
    let (first, second) = (Flag::new(), Flag::new());
    first.raise(Interruption::Signal);
    second.raise(Interruption::Requested);
    let tokens = (&first, &second);
    let listeners = (&left, &right);
    let outcome = run(ControlRef::new(&tokens, &listeners), CALL, |call| {
        call.within(Named("block"), |block| {
            block.event(Level::Info, || 5);
            block.check()
        })
    });
    assert_eq!(
        outcome,
        Outcome::Interrupted {
            reason: Interruption::Signal,
            residue: ()
        }
    );
    for record in [left_out.record(), right_out.record()] {
        assert_eq!(record.children[0].1.events, [5]);
    }
}

fn three_deep_check(control: ControlRef<'_, Named>) {
    run(control, CALL, |call| {
        call.within(Named("block"), |block| {
            block.within(Named("run"), |run| run.check())
        })
    });
}

#[test]
fn a_token_is_asked_once_per_safe_point_however_deep() {
    let checks = CountsChecks::default();
    three_deep_check(ControlRef::new(&checks, &()));
    assert_eq!(checks.count(), 1);
}

#[test]
fn beside_a_listener_that_opens_its_own_child_it_is_still_asked_once() {
    let checks = CountsChecks::default();
    let (recorder, outbox) = Recorder::<Named>::new();
    three_deep_check(ControlRef::new(&checks, &recorder));
    assert_eq!(checks.count(), 1);
    let record = outbox.record();
    assert_eq!(record.children[0].1.children[0].0, Named("run"));
}

#[test]
fn checks_reach_the_call_through_unheard_scopes() {
    let flag = Flag::new();
    let outcome = run(ControlRef::new(&flag, &()), CALL, |call| {
        call.within(Named("block"), |block| {
            block.within(Named("run"), |run| {
                run.event(Level::Info, || unreachable!("unheard"));
                flag.raise(Interruption::Signal);
                run.check()
            })
        })
    });
    assert_eq!(
        outcome,
        Outcome::Interrupted {
            reason: Interruption::Signal,
            residue: ()
        }
    );
}

#[test]
fn an_interruption_reads_as_its_cause() {
    use inflight::Interruption;
    assert_eq!(Interruption::Signal.to_string(), "a signal");
    assert_eq!(Interruption::Deadline.to_string(), "its deadline");
    assert_eq!(Interruption::Requested.to_string(), "the caller");
    assert_eq!(
        Interruption::Rule("fill cap").to_string(),
        "the rule fill cap"
    );
}
