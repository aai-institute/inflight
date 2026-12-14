use std::ops::ControlFlow;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;

use inflight::{
    run, run_fallible, try_run, Closed, Collect, Control, Ended, Flag, Halt, Interrupt,
    Interrupting, Interruption, Outcome, Progress, Reports, Rule, Scope, Timings, Within,
};
mod common;
use common::{Recorded, Recorder, Recording};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Named(&'static str);

impl Reports for Named {
    type Event = Vec<u32>;
    fn name(&self) -> &'static str {
        self.0
    }
}

const CALL: Named = Named("call");

type Kept = Recorded<Named>;

fn recorder() -> (Recorder<Named>, Recording<Named>) {
    Recorder::new()
}

fn ended(record: &Kept) -> Option<Ended> {
    record.closed.map(|Closed { ended, .. }| ended)
}

#[test]
fn nothing_is_built_for_an_unheard_scope() {
    let outcome = run(Control::default(), CALL, |call: &Scope<'_, Named>| {
        call.within(Named("block"), |block| {
            block.event(|| unreachable!("nothing hears this scope"));
            block.check()
        })
    });
    assert_eq!(outcome, Outcome::Completed(()));
}

#[test]
fn a_recorder_keeps_the_tree_in_starting_order() {
    let (recorder, outbox) = recorder();
    let outcome = run(Control::new(&(), &recorder), CALL, |call| {
        call.event(|| vec![1]);
        for name in ["first", "second"] {
            call.within(Named(name), |block| {
                block.within(Named("run"), |run| {
                    run.progress(3, Some(4));
                    run.event(|| vec![1, 2]);
                    Ok(())
                })
            })?;
        }
        Ok(())
    });
    assert_eq!(outcome, Outcome::Completed(()));
    let mut calls = outbox.calls();
    assert_eq!(calls.len(), 1);
    let (root, record) = calls.remove(0);
    assert_eq!(root, CALL, "the call is named by its root");
    assert_eq!(record.events, [vec![1]]);
    assert_eq!(ended(&record), Some(Ended::Completed));
    let names: Vec<_> = record.children.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, [Named("first"), Named("second")]);
    let (_, block) = &record.children[1];
    assert_eq!(ended(block), Some(Ended::Completed));
    let (name, run) = &block.children[0];
    assert_eq!(*name, Named("run"));
    assert_eq!(run.events, [vec![1, 2]]);
    assert_eq!(
        run.progress,
        Some(Progress {
            done: 3,
            total: Some(4)
        })
    );
}

#[test]
fn parallel_scopes_each_keep_their_own_record() {
    let (recorder, outbox) = recorder();
    let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
    run(Control::new(&(), &recorder), CALL, |call| {
        thread::scope(|threads| {
            for (k, name) in names.into_iter().enumerate() {
                threads.spawn(move || {
                    call.within(Named(name), |block| {
                        block.event(|| vec![k as u32]);
                        block.progress(k as u64, None);
                        Ok::<_, Interruption>(())
                    })
                });
            }
        });
        Ok(())
    });
    let record = outbox.record();
    assert_eq!(record.children.len(), names.len());
    for (Named(name), block) in &record.children {
        let k = names.iter().position(|n| n == name).expect("one of ours") as u32;
        assert_eq!(block.events, [vec![k]]);
        assert_eq!(block.progress.map(|p| p.done), Some(u64::from(k)));
        assert_eq!(ended(block), Some(Ended::Completed));
    }
}

#[derive(Debug, PartialEq)]
enum Failure {
    Bad,
    Interrupted(Interruption),
}

impl From<Interruption> for Failure {
    fn from(reason: Interruption) -> Self {
        Failure::Interrupted(reason)
    }
}

impl Interrupting for Failure {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Failure::Interrupted(reason) => Some(*reason),
            Failure::Bad => None,
        }
    }
}

#[test]
fn a_scope_ends_as_its_body_returns() {
    let (recorder, outbox) = recorder();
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
    assert_eq!(
        outcome,
        Ok(Outcome::Interrupted {
            reason: Interruption::Requested,
            residue: ()
        }),
        "an error an interruption caused is moot"
    );
    let record = outbox.record();
    let ends: Vec<_> = record.children.iter().map(|(_, r)| ended(r)).collect();
    assert_eq!(
        ends,
        [
            Some(Ended::Failed),
            Some(Ended::Unwound),
            Some(Ended::Interrupted(Interruption::Requested))
        ]
    );
    assert_eq!(
        ended(&record),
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
fn a_rule_hears_inside_every_scope_by_default_and_its_interruption_holds() {
    let heard = AtomicU32::new(0);
    let budget = Rule::new("budget", |_: &Vec<u32>| {
        heard.fetch_add(1, Ordering::Relaxed) + 1 >= 2
    });
    let outcome = run(Control::new(&budget, &budget), CALL, |call| {
        call.within(Named("first"), |first| {
            first.event(Vec::new);
            first.check()?;
            first.event(Vec::new);
            first.check()
        })?;
        panic!("the second event interrupted the call");
        #[allow(unreachable_code)]
        Ok(())
    });
    assert_eq!(budget.interruption(), Interruption::Rule("budget"));
    assert_eq!(
        outcome,
        Outcome::Interrupted {
            reason: budget.interruption(),
            residue: ()
        }
    );
}

/// Counts the checks it is asked: once per safe point, however deep.
#[derive(Default)]
struct Checks(AtomicU32);

impl Interrupt for Checks {
    fn check(&self) -> ControlFlow<Interruption> {
        self.0.fetch_add(1, Ordering::Relaxed);
        ControlFlow::Continue(())
    }
}

fn three_deep_check(control: Control<'_, Named>) {
    run(control, CALL, |call| {
        call.within(Named("block"), |block| {
            block.within(Named("run"), |run| run.check())
        })
    });
}

#[test]
fn a_token_is_asked_once_per_safe_point_however_deep() {
    let checks = Checks::default();
    three_deep_check(Control::new(&checks, &()));
    assert_eq!(checks.0.load(Ordering::Relaxed), 1);
}

#[test]
fn beside_a_listener_that_opens_its_own_child_it_is_still_asked_once() {
    let (checks, (recorder, outbox)) = (Checks::default(), recorder());
    three_deep_check(Control::new(&checks, &recorder));
    assert_eq!(checks.0.load(Ordering::Relaxed), 1);
    let record = outbox.record();
    assert_eq!(record.children[0].1.children[0].0, Named("run"));
}

#[test]
fn checks_reach_the_call_through_unheard_scopes() {
    let flag = Flag::new();
    let outcome = run(Control::new(&flag, &()), CALL, |call| {
        call.within(Named("block"), |block| {
            block.within(Named("run"), |run| {
                run.event(|| unreachable!("unheard"));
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
fn a_pair_hears_both_and_asks_the_first_first() {
    let ((left, left_out), (right, right_out)) = (recorder(), recorder());
    let (first, second) = (Flag::new(), Flag::new());
    first.raise(Interruption::Signal);
    second.raise(Interruption::Requested);
    let tokens = (&first, &second);
    let listeners = (&left, &right);
    let outcome = run(Control::new(&tokens, &listeners), CALL, |call| {
        call.within(Named("block"), |block| {
            block.event(|| vec![5]);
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
        assert_eq!(record.children[0].1.events, [vec![5]]);
    }
}

#[test]
fn timings_sum_each_kind_of_scope_under_its_name() {
    let timings = Timings::new();
    run(Control::new(&(), &timings), CALL, |call| {
        for _ in 0..2 {
            call.within(Named("block"), |block| {
                block.within(Named("run"), |_| Ok::<_, Interruption>(()))
            })?;
        }
        Ok(())
    });
    let totals = timings.totals();
    let names: Vec<_> = totals.keys().copied().collect();
    assert_eq!(names, ["block", "call", "run"]);
    assert!(totals["run"] <= totals["block"]);
    assert!(totals["block"] <= totals["call"]);
}

#[test]
fn collect_keeps_the_events_it_picks_from_every_scope() {
    let collect = Collect::new(|event: &Vec<u32>| event.first().copied());
    run(Control::new(&(), &collect), CALL, |call| {
        call.event(|| vec![1]);
        call.within(Named("block"), |block| {
            block.event(Vec::new);
            block.event(|| vec![3, 4]);
            Ok(())
        })
    });
    assert_eq!(collect.into_inner(), [1, 3]);
}

/// An outer algorithm that nests `Named` calls, as within nests approx-chol's builds.
#[derive(Clone, Debug, PartialEq)]
enum OuterScope {
    Rung(u32),
    Inner(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
enum OuterEvent {
    Iteration,
    Inner(Vec<u32>),
}

impl Reports for OuterScope {
    type Event = OuterEvent;
    fn name(&self) -> &'static str {
        match self {
            OuterScope::Rung(_) => "rung",
            OuterScope::Inner(name) => name,
        }
    }
}

impl Within<Named> for OuterScope {
    fn scope(Named(name): &Named) -> Self {
        OuterScope::Inner(name)
    }
    fn event(event: &Vec<u32>) -> Option<OuterEvent> {
        Some(OuterEvent::Inner(event.clone()))
    }
}

type OuterRecord = Recorded<OuterScope>;

fn outer_recorder() -> (Recorder<OuterScope>, Recording<OuterScope>) {
    Recorder::new()
}

fn outer_ended(record: &OuterRecord) -> Option<Ended> {
    record.closed.map(|closed| closed.ended)
}

const OUTER: OuterScope = OuterScope::Rung(0);
const INNER: Named = Named("inner");

#[test]
fn a_nested_call_joins_the_outer_tree_under_its_root() {
    let (recorder, outbox) = outer_recorder();
    run(Control::new(&(), &recorder), OUTER, |call| {
        call.within(OuterScope::Rung(1), |rung| {
            rung.event(|| OuterEvent::Iteration);
            let inner = rung.nest(|control| {
                Ok::<_, Interruption>(run(control, INNER, |inner| {
                    inner.progress(1, Some(2));
                    inner.within(Named("block"), |block| {
                        block.event(|| vec![4, 2]);
                        block.progress(1, Some(1));
                        Ok(())
                    })
                }))
            })?;
            assert_eq!(inner, Outcome::Completed(()));
            Ok(())
        })
    });
    let record = outbox.record();
    let (scope, rung) = &record.children[0];
    assert_eq!(*scope, OuterScope::Rung(1));
    assert_eq!(rung.events, [OuterEvent::Iteration]);
    assert_eq!(outer_ended(rung), Some(Ended::Completed));
    let (scope, nest) = &rung.children[0];
    assert_eq!(
        *scope,
        OuterScope::Inner("inner"),
        "the inner root names it"
    );
    assert_eq!(nest.progress.map(|p| p.done), Some(1));
    assert_eq!(outer_ended(nest), Some(Ended::Completed));
    let (scope, block) = &nest.children[0];
    assert_eq!(*scope, OuterScope::Inner("block"));
    assert_eq!(block.events, [OuterEvent::Inner(vec![4, 2])]);
    assert_eq!(block.progress.map(|p| p.done), Some(1));
    assert_eq!(outer_ended(block), Some(Ended::Completed));
}

#[test]
fn one_scope_can_nest_two_inner_calls() {
    let (recorder, outbox) = outer_recorder();
    run(Control::new(&(), &recorder), OUTER, |call| {
        for name in ["reduce", "factor"] {
            call.nest(|control| run(control, Named(name), |_| Ok(())).into_result())?;
        }
        Ok(())
    });
    let names: Vec<_> = outbox
        .record()
        .children
        .into_iter()
        .map(|(scope, _)| scope)
        .collect();
    assert_eq!(
        names,
        [OuterScope::Inner("reduce"), OuterScope::Inner("factor")]
    );
}

#[test]
fn a_nested_interruption_interrupts_the_outer_call() {
    let (recorder, outbox) = outer_recorder();
    let flag = Flag::new();
    let outcome = run(Control::new(&flag, &recorder), OUTER, |call| {
        call.within(OuterScope::Rung(2), |rung| {
            let inner = rung.nest(|control| {
                Ok::<_, Interruption>(run(control, INNER, |inner| {
                    inner.within(Named("block"), |block| {
                        flag.raise(Interruption::Signal);
                        block.check()
                    })
                }))
            })?;
            assert_eq!(
                inner,
                Outcome::Interrupted {
                    reason: Interruption::Signal,
                    residue: ()
                }
            );
            rung.check()
        })
    });
    assert_eq!(
        outcome,
        Outcome::Interrupted {
            reason: Interruption::Signal,
            residue: ()
        }
    );
    let record = outbox.record();
    let (_, rung) = &record.children[0];
    let (_, nest) = &rung.children[0];
    let (_, block) = &nest.children[0];
    let signal = Some(Ended::Interrupted(Interruption::Signal));
    assert_eq!(outer_ended(block), signal);
    assert_eq!(outer_ended(nest), signal);
    assert_eq!(outer_ended(rung), signal);
}

#[test]
fn a_nested_safe_point_asks_the_outer_token_once() {
    let checks = Checks::default();
    run(Control::new(&checks, &()), OUTER, |call| {
        let _ = call.nest(|control| {
            run(control, INNER, |inner| {
                inner.within(Named("block"), |block| {
                    block.within(Named("run"), |run| run.check())
                })
            })
            .into_result()
        });
        Ok(())
    });
    assert_eq!(checks.0.load(Ordering::Relaxed), 1);
}

#[test]
fn an_inner_only_stop_closes_the_outer_mirror_as_stopped() {
    let (recorder, outbox) = outer_recorder();
    let inner_flag = Flag::new();
    inner_flag.raise(Interruption::Signal);
    let outcome = run(Control::new(&(), &recorder), OUTER, |call| {
        call.within(OuterScope::Rung(1), |rung| {
            let inner = rung.nest(|control| {
                let tokens = (control.interrupt(), &inner_flag);
                Ok::<_, Interruption>(run(
                    Control::new(&tokens, control.listen()),
                    INNER,
                    |inner| inner.within(Named("block"), |block| block.check()),
                ))
            })?;
            assert_eq!(
                inner,
                Outcome::Interrupted {
                    reason: Interruption::Signal,
                    residue: ()
                }
            );
            rung.check()
        })
    });
    assert_eq!(outcome, Outcome::Completed(()), "the outer call goes on");
    let record = outbox.record();
    assert_eq!(outer_ended(&record), Some(Ended::Completed));
    let (_, rung) = &record.children[0];
    assert_eq!(outer_ended(rung), Some(Ended::Completed));
    let (scope, nest) = &rung.children[0];
    assert_eq!(*scope, OuterScope::Inner("inner"));
    let signal = Some(Ended::Interrupted(Interruption::Signal));
    assert_eq!(outer_ended(nest), signal, "the inner root's twin");
    assert_eq!(outer_ended(&nest.children[0].1), signal);
}

// An inner call interrupted only by its own token, carried out with `?`.
fn inner_own<E: From<Interruption>>(call: &Scope<'_, OuterScope>, own: &Flag) -> Result<(), E> {
    call.nest(|control| {
        let tokens = (control.interrupt(), own);
        run(Control::new(&tokens, control.listen()), INNER, |inner| {
            inner.check()
        })
        .into_result()
        .map_err(E::from)
    })
}

#[test]
fn an_inner_interruption_carried_out_ends_the_call_alike_under_every_runner() {
    let own = Flag::new();
    own.raise(Interruption::Signal);
    let interrupted = Outcome::Interrupted {
        reason: Interruption::Signal,
        residue: (),
    };
    let (recorder, outbox) = outer_recorder();
    let outcome = try_run(Control::new(&(), &recorder), OUTER, |call| {
        inner_own::<Failure>(call, &own)
    });
    assert_eq!(outcome, Ok(interrupted.clone()), "try_run");
    let tried = outbox.record();
    let (recorder, outbox) = outer_recorder();
    let outcome = run(Control::new(&(), &recorder), OUTER, |call| {
        inner_own::<Interruption>(call, &own)
    });
    assert_eq!(outcome, interrupted, "run");
    let ran = outbox.record();
    let (recorder, outbox) = outer_recorder();
    let outcome = run_fallible(Control::new(&(), &recorder), OUTER, |call| {
        inner_own::<Halt<Failure>>(call, &own)
    });
    assert_eq!(outcome, Ok(interrupted), "run_fallible");
    let fell = outbox.record();
    for record in [tried, ran, fell] {
        let signal = Some(Ended::Interrupted(Interruption::Signal));
        assert_eq!(
            outer_ended(&record),
            signal,
            "the root heard as the runner returns"
        );
        assert_eq!(
            outer_ended(&record.children[0].1),
            signal,
            "the inner root's twin"
        );
    }
}
