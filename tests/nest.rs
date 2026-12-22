//! A call nested in another's scope: its twin in the outer tree, its vocabulary mapped through
//! `Nests`, and the outer token asked at its safe points.

use std::fmt::Debug;
use std::rc::Rc;
use std::sync::Mutex;
use std::thread;

use rstest::rstest;

use inflight::{
    run, run_fallible, try_run, Control, Convergence, Ended, Flag, Halt, Interruption, Level,
    Listen, Nests, Outcome, Reports, Scope,
};
mod common;
use common::{AsOne, CountsChecks, Failure, Message, Named, Recorder, CALL};

/// An outer algorithm that nests `Named` calls, as within nests approx-chol's builds.
#[derive(Clone, Debug, PartialEq)]
enum OuterScope {
    Rung(u32),
    Inner(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
enum OuterEvent {
    Iteration,
    Inner(u64),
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

impl Nests<Named> for OuterScope {
    fn scope(Named(name): &Named) -> Self {
        OuterScope::Inner(name)
    }
    fn event(event: &u64) -> OuterEvent {
        OuterEvent::Inner(*event)
    }
}

const OUTER: OuterScope = OuterScope::Rung(0);
const INNER: Named = Named("inner");

#[test]
fn a_nested_call_joins_the_outer_tree_under_its_root() {
    let (recorder, outbox) = Recorder::<OuterScope>::new();
    let _ = run(Control::new(&(), &recorder), OUTER, |call| {
        call.within(OuterScope::Rung(1), |rung| {
            rung.event(Level::Info, || OuterEvent::Iteration);
            let inner = rung.nest(|control| {
                Ok::<_, Interruption>(run(control, INNER, |inner| {
                    inner.count(2, "blocks").advance(1);
                    inner.within(Named("block"), |block| {
                        block.event(Level::Info, || 42);
                        block.count(1, "steps").complete();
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
    assert_eq!(rung.ended(), Some(Ended::Completed));
    let (scope, twin) = &rung.children[0];
    assert_eq!(
        *scope,
        OuterScope::Inner("inner"),
        "the inner root names it"
    );
    assert_eq!(twin.progress.map(|p| p.done), Some(1));
    assert_eq!(twin.ended(), Some(Ended::Completed));
    let (scope, block) = &twin.children[0];
    assert_eq!(*scope, OuterScope::Inner("block"));
    assert_eq!(block.events, [OuterEvent::Inner(42)]);
    assert_eq!(block.progress.map(|p| p.done), Some(1));
    assert_eq!(block.ended(), Some(Ended::Completed));
}

#[test]
fn an_inlined_call_s_root_reports_as_the_scope_that_runs_it() {
    let (recorder, outbox) = Recorder::<OuterScope>::new();
    let _ = run(Control::new(&(), &recorder), OuterScope::Rung(0), |solve| {
        solve.nest_inline(|control| {
            run(control, INNER, |inner| {
                inner.count(2, "blocks").advance(1);
                inner.event(Level::Info, || 7);
                inner.within(Named("block"), |_| Ok(()))
            })
            .into_result()
        })?;
        solve.event(Level::Info, || OuterEvent::Iteration);
        Ok(())
    });
    let solve = outbox.record();
    assert_eq!(solve.progress.map(|p| p.done), Some(1));
    assert_eq!(
        solve.events,
        [OuterEvent::Inner(7), OuterEvent::Iteration],
        "it goes on after the inner call"
    );
    assert_eq!(solve.ended(), Some(Ended::Completed));
    let scopes: Vec<_> = solve.children.iter().map(|(scope, _)| scope).collect();
    assert_eq!(scopes, [&OuterScope::Inner("block")]);
}

#[test]
fn an_inlined_call_is_interrupted_with_its_caller_and_converges_as_its_scope() {
    #[derive(Default)]
    struct Estimates(Mutex<Vec<f64>>);
    impl Listen<OuterScope> for Estimates {
        fn converge(&self, convergence: Convergence) {
            self.0.lock().unwrap().push(convergence.estimate);
        }
    }
    let (flag, estimates) = (Flag::new(), Estimates::default());
    let outcome = run(Control::new(&flag, &estimates), OUTER, |solve| {
        solve.nest_inline(|control| {
            run(control, INNER, |inner| {
                inner.converge(1e-8).estimate(0.5);
                flag.raise(Interruption::Requested);
                inner.check()
            })
            .into_result()
        })
    });
    assert_eq!(outcome.into_result(), Err(Interruption::Requested));
    assert_eq!(*estimates.0.lock().unwrap(), [0.5]);
}

// An inlined root's steps would overwrite the scope's count, or an earlier inlined root's.
#[rstest]
#[case::the_scope_s(false)]
#[case::an_inlined_root_s(true)]
#[cfg(debug_assertions)]
#[should_panic(expected = "count steps in a part of its own")]
fn an_inlined_root_s_count_beside_another_is_caught_in_debug_builds(#[case] inlined: bool) {
    let (recorder, _outbox) = Recorder::<OuterScope>::new();
    let _ = run(Control::new(&(), &recorder), OUTER, |solve| {
        let count = |total, unit| {
            solve.nest_inline(|control| {
                try_run(control, INNER, |inner| {
                    inner.count(total, unit).advance(1);
                    Ok::<_, Interruption>(())
                })
            })
        };
        match inlined {
            true => count(2, "columns")?,
            false => solve.count(2, "columns").advance(1),
        }
        count(100, "steps")
    });
}

#[test]
fn one_scope_can_nest_two_inner_calls() {
    let (recorder, outbox) = Recorder::<OuterScope>::new();
    let _ = run(Control::new(&(), &recorder), OUTER, |call| {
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
fn parallel_scopes_each_nest_their_own_inner_call() {
    let (recorder, outbox) = Recorder::<OuterScope>::new();
    let _ = run(Control::new(&(), &recorder), OUTER, |call| {
        thread::scope(|threads| {
            for k in 0..4u32 {
                threads.spawn(move || {
                    call.within(OuterScope::Rung(k), |rung| {
                        rung.nest(|control| {
                            run(control, INNER, |inner| {
                                inner.event(Level::Info, || u64::from(k));
                                inner.check()
                            })
                            .into_result()
                        })
                    })
                });
            }
        });
        Ok(())
    });
    let record = outbox.record();
    assert_eq!(record.children.len(), 4);
    for (scope, rung) in &record.children {
        let OuterScope::Rung(k) = *scope else {
            panic!("{scope:?}")
        };
        let [(twin, inner)] = &rung.children[..] else {
            panic!("{rung:?}")
        };
        assert_eq!(*twin, OuterScope::Inner("inner"));
        assert_eq!(inner.events, [OuterEvent::Inner(u64::from(k))]);
        assert_eq!(inner.ended(), Some(Ended::Completed));
    }
}

#[test]
fn a_nested_roots_progress_is_its_twins_and_leaves_the_outer_count_alone() {
    let tally = AsOne::default();
    let (recorder, outbox) = Recorder::<OuterScope>::new();
    let _ = run(Control::new(&(), &(&tally, &recorder)), OUTER, |call| {
        call.within(OuterScope::Rung(1), |rung| {
            let calls = rung.count(2, "calls");
            for _ in 0..2 {
                rung.nest(|control| {
                    run(control, INNER, |inner| {
                        inner.count(1000, "steps").advance(500);
                        Ok(())
                    })
                    .into_result()
                })?;
                calls.advance(1);
            }
            Ok::<_, Interruption>(())
        })
    });
    assert_eq!(
        tally.progress(),
        [
            (0, Some(2)),
            (0, Some(1000)),
            (500, Some(1000)),
            (1, Some(2)),
            (0, Some(1000)),
            (500, Some(1000)),
            (2, Some(2))
        ],
        "a listener kept for children hears both counts, each its own"
    );
    let record = outbox.record();
    let (_, rung) = &record.children[0];
    let done = |p: Option<inflight::Progress>| p.map(|p| (p.done, p.total));
    assert_eq!(done(rung.progress), Some((2, Some(2))));
    assert_eq!(rung.children.len(), 2);
    for (scope, twin) in &rung.children {
        assert_eq!(*scope, OuterScope::Inner("inner"));
        assert_eq!(done(twin.progress), Some((500, Some(1000))));
    }
}

#[test]
fn a_nested_interruption_interrupts_the_outer_call() {
    let (recorder, outbox) = Recorder::<OuterScope>::new();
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
    let (_, twin) = &rung.children[0];
    let (_, block) = &twin.children[0];
    let signal = Some(Ended::Interrupted(Interruption::Signal));
    assert_eq!(block.ended(), signal);
    assert_eq!(twin.ended(), signal);
    assert_eq!(rung.ended(), signal);
}

#[test]
fn an_inner_only_interruption_ends_its_twin_but_not_the_outer_call() {
    let (recorder, outbox) = Recorder::<OuterScope>::new();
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
    assert_eq!(record.ended(), Some(Ended::Completed));
    let (_, rung) = &record.children[0];
    assert_eq!(rung.ended(), Some(Ended::Completed));
    let (scope, twin) = &rung.children[0];
    assert_eq!(*scope, OuterScope::Inner("inner"));
    let signal = Some(Ended::Interrupted(Interruption::Signal));
    assert_eq!(twin.ended(), signal, "the inner root's twin");
    assert_eq!(twin.children[0].1.ended(), signal);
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
    let (recorder, outbox) = Recorder::<OuterScope>::new();
    let outcome = try_run(Control::new(&(), &recorder), OUTER, |call| {
        inner_own::<Failure>(call, &own)
    });
    assert_eq!(
        outcome,
        Err(Failure::Interrupted(Interruption::Signal)),
        "try_run"
    );
    let tried = outbox.record();
    let (recorder, outbox) = Recorder::<OuterScope>::new();
    let outcome = run(Control::new(&(), &recorder), OUTER, |call| {
        inner_own::<Interruption>(call, &own)
    });
    assert_eq!(outcome, interrupted, "run");
    let ran = outbox.record();
    let (recorder, outbox) = Recorder::<OuterScope>::new();
    let outcome = run_fallible(Control::new(&(), &recorder), OUTER, |call| {
        inner_own::<Halt<Failure>>(call, &own)
    });
    assert_eq!(outcome, Ok(interrupted), "run_fallible");
    let fell = outbox.record();
    for record in [tried, ran, fell] {
        let signal = Some(Ended::Interrupted(Interruption::Signal));
        assert_eq!(
            record.ended(),
            signal,
            "the root heard as the runner returns"
        );
        assert_eq!(
            record.children[0].1.ended(),
            signal,
            "the inner root's twin"
        );
    }
}

#[test]
fn a_nested_safe_point_asks_the_outer_token_once() {
    let checks = CountsChecks::default();
    let _ = run(Control::new(&checks, &()), OUTER, |call| {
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
    assert_eq!(checks.count(), 1);
}

#[test]
fn parallel_inner_safe_points_ask_the_outer_token_once_each() {
    let checks = CountsChecks::default();
    let _ = run(Control::new(&checks, &()), OUTER, |call| {
        let _ = call.nest(|control| {
            run(control, INNER, |inner: &Scope<'_, Named>| {
                thread::scope(|threads| {
                    for _ in 0..4 {
                        threads.spawn(|| inner.within(Named("block"), |b| b.check()));
                    }
                });
                Ok(())
            })
            .into_result()
        });
        Ok(())
    });
    assert_eq!(checks.count(), 4);
}

fn inner_work(control: Control<'_, Named>, name: &'static str) -> Outcome<()> {
    run(control, Named(name), |call| {
        call.within(Named("work"), |work| work.check())
    })
}

// approx-chol's `factorize_complement` shape: the nest is let-bound and outlives the inner call.
#[test]
fn a_let_bound_nest_closes_before_its_sibling_opens() {
    let (recorder, outbox) = Recorder::<OuterScope>::new();
    let _ = run(Control::new(&(), &recorder), OUTER, |call| {
        let _ = call.nest(|reducing| inner_work(reducing, "reducing").into_result());
        call.within(OuterScope::Rung(1), |_| Ok::<_, Interruption>(()))
    });
    let lines = outbox.lines();
    let close = lines
        .iter()
        .position(|l| l.starts_with("close Inner(\"reducing\")"))
        .unwrap();
    let open = lines.iter().position(|l| l == "open Rung(1)").unwrap();
    assert!(close < open, "{lines:#?}");
}

#[test]
fn a_reused_nest_opens_a_twin_per_inner_call_each_ending_as_it_ended() {
    let (recorder, outbox) = Recorder::<OuterScope>::new();
    let flag = Flag::new();
    let outcome = run(Control::new(&flag, &recorder), OUTER, |call| {
        call.nest(|nest| {
            inner_work(nest, "phase").into_result()?;
            flag.raise(Interruption::Requested);
            let second = inner_work(nest, "phase");
            assert!(matches!(second, Outcome::Interrupted { .. }));
            second.into_result()
        })
    });
    assert!(matches!(outcome, Outcome::Interrupted { .. }));
    let lines = outbox.lines();
    let phases: Vec<_> = lines
        .iter()
        .filter(|l| l.starts_with("close Inner(\"phase\")"))
        .collect();
    assert_eq!(
        phases,
        [
            "close Inner(\"phase\") Completed",
            "close Inner(\"phase\") Interrupted(Requested)"
        ],
        "{lines:#?}"
    );
}

// A library entry point with a fast path that never starts a call.
fn solve_unless_empty(control: Control<'_, Named>, n: usize) -> Result<(), Interruption> {
    if n == 0 {
        return Ok(());
    }
    try_run(control, INNER, |call| {
        call.check()?;
        Ok(())
    })
}

// How the twin ended, if the library started a call.
fn twin_end(n: usize) -> Option<Ended> {
    let (recorder, outbox) = Recorder::<Named>::new();
    let outcome = run(Control::new(&(), &recorder), CALL, |call| {
        call.nest(|control| solve_unless_empty(control, n))?;
        Ok(())
    });
    assert_eq!(outcome, Outcome::Completed(()));
    let record = outbox.record();
    assert_eq!(record.ended(), Some(Ended::Completed));
    record.children.first().map(|(scope, twin)| {
        assert_eq!(*scope, INNER);
        twin.ended().expect("closed")
    })
}

#[test]
fn a_nest_whose_inner_call_completes_ends_its_twin_completed() {
    assert_eq!(twin_end(3), Some(Ended::Completed));
}

#[test]
fn a_nest_whose_library_skips_the_call_opens_no_twin() {
    assert_eq!(twin_end(0), None);
}

#[test]
fn a_nest_whose_body_fails_after_the_call_keeps_the_twins_end() {
    let (recorder, outbox) = Recorder::<Named>::new();
    let outcome = try_run(Control::new(&(), &recorder), CALL, |call| {
        call.nest(|control| {
            solve_unless_empty(control, 3)?;
            Err::<(), _>(Failure::Bad)
        })
    });
    assert_eq!(outcome, Err(Failure::Bad));
    let record = outbox.record();
    assert_eq!(record.ended(), Some(Ended::Failed));
    // The twin is the inner call's root, which completed before the body failed.
    assert_eq!(record.children[0].1.ended(), Some(Ended::Completed));
}

// Three vocabularies, each nesting the next: Leaf calls under Mid calls under Top.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Leaf;

impl Reports for Leaf {
    type Event = u64;
    fn name(&self) -> &'static str {
        "leaf"
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mid {
    Root,
    Leaf,
}

impl Reports for Mid {
    type Event = u64;
    fn name(&self) -> &'static str {
        match self {
            Mid::Root => "mid",
            Mid::Leaf => "leaf",
        }
    }
}

impl Nests<Leaf> for Mid {
    fn scope(_: &Leaf) -> Self {
        Mid::Leaf
    }
    fn event(event: &u64) -> u64 {
        event + 10
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Top {
    Root,
    Mid,
    Leaf,
}

impl Reports for Top {
    type Event = u64;
    fn name(&self) -> &'static str {
        match self {
            Top::Root => "top",
            Top::Mid => "mid",
            Top::Leaf => "leaf",
        }
    }
}

impl Nests<Mid> for Top {
    fn scope(mid: &Mid) -> Self {
        match mid {
            Mid::Root => Top::Mid,
            Mid::Leaf => Top::Leaf,
        }
    }
    fn event(event: &u64) -> u64 {
        event + 100
    }
}

fn leaf(control: Control<'_, Leaf>) -> Outcome<()> {
    run(control, Leaf, |leaf| {
        (0..3).try_for_each(|k| {
            leaf.event(Level::Info, || k);
            leaf.check()
        })
    })
}

fn mid(control: Control<'_, Mid>) -> Outcome<()> {
    run(control, Mid::Root, |mid| {
        mid.nest(|control| leaf(control).into_result())
    })
}

#[test]
fn three_vocabularies_nest_and_each_report_is_heard_once() {
    let checks = CountsChecks::default();
    let tally = AsOne::default();
    let (recorder, outbox) = Recorder::<Top>::new();
    let outcome = run(
        Control::new(&checks, &(&tally, &recorder)),
        Top::Root,
        |top| top.nest(|control| mid(control).into_result()),
    );
    assert_eq!(outcome, Outcome::Completed(()));
    assert_eq!(checks.count(), 3, "once per safe point");
    assert_eq!(
        (tally.events(), tally.closes()),
        (3, 3),
        "a listener kept for children hears through both nests once"
    );
    let record = outbox.record();
    assert_eq!(record.ended(), Some(Ended::Completed));
    let [(Top::Mid, mid)] = &record.children[..] else {
        panic!("{record:?}")
    };
    assert_eq!(mid.ended(), Some(Ended::Completed));
    let [(Top::Leaf, leaf)] = &mid.children[..] else {
        panic!("{mid:?}")
    };
    assert_eq!(leaf.ended(), Some(Ended::Completed));
    assert_eq!(leaf.events, [110, 111, 112], "mapped by each vocabulary");
}

// An outer vocabulary whose events are a primitive: `From<&u64> for u64` is the identity, so
// `From` could not map.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Counted {
    Phase,
    Solve,
}

impl Reports for Counted {
    type Event = u64;
    fn name(&self) -> &'static str {
        match self {
            Self::Phase => "phase",
            Self::Solve => "solve",
        }
    }
}

impl Nests<Named> for Counted {
    fn scope(_: &Named) -> Self {
        Counted::Solve
    }
    fn event(k: &u64) -> u64 {
        k * 10
    }
}

fn count_to_four(control: Control<'_, Named>) -> Outcome<u64> {
    run(control, Named("solve"), |solve| {
        (0..4).try_for_each(|k| {
            solve.event(Level::Info, || k);
            solve.check()
        })?;
        Ok(4)
    })
}

#[test]
fn a_nest_maps_events_of_a_primitive_type() {
    let (recorder, outbox) = Recorder::<Counted>::new();
    let outcome = run(
        Control::new(&(), &recorder),
        Counted::Phase,
        |call: &Scope<'_, Counted>| call.nest(|control| count_to_four(control).into_result()),
    );
    assert_eq!(outcome, Outcome::Completed(4));
    let phase = outbox.record();
    let (scope, solve) = &phase.children[0];
    assert_eq!(
        (*scope, &solve.events[..]),
        (Counted::Solve, &[0, 10, 20, 30][..])
    );
}

fn counted(solve: &Scope<'_, Named>, flag: &Flag) -> Result<u64, Interruption> {
    for k in 0..4 {
        solve.event(Level::Info, || k);
        if k == 2 {
            flag.raise(Interruption::Requested);
        }
        solve.check()?;
    }
    Ok(4)
}

#[test]
fn a_part_in_another_vocabulary_is_one_call() {
    let (recorder, outbox) = Recorder::<Counted>::new();
    let flag = Flag::new();
    let outcome = run(
        Control::new(&flag, &recorder),
        Counted::Phase,
        |call: &Scope<'_, Counted>| call.nest_as(Named("solve"), |solve| counted(solve, &flag)),
    );
    assert_eq!(
        outcome,
        Outcome::Interrupted {
            reason: Interruption::Requested,
            residue: ()
        }
    );
    let phase = outbox.record();
    let (scope, solve) = &phase.children[0];
    assert_eq!(
        (*scope, &solve.events[..]),
        (Counted::Solve, &[0, 10, 20][..])
    );
}

// One message vocabulary a library owner's sink hears every algorithm in.
#[derive(Debug, PartialEq)]
struct Said(String);

impl Reports for Said {
    type Event = String;
    fn name(&self) -> &'static str {
        "said"
    }
}

impl<S: Reports + Debug> Nests<S> for Said
where
    S::Event: Debug,
{
    fn scope(scope: &S) -> Self {
        Said(format!("{scope:?}"))
    }
    fn event(event: &S::Event) -> String {
        format!("{event:?}")
    }
}

#[test]
fn one_recorder_hears_two_vocabularies_with_distinct_ids() {
    let (recorder, outbox) = Recorder::<Said>::new();
    count_to_four(Control::new(&(), &recorder))
        .completed()
        .expect("never interrupted");
    run(Control::new(&(), &recorder), OUTER, |rung| {
        rung.event(Level::Info, || OuterEvent::Iteration);
        rung.check()
    })
    .completed()
    .expect("never interrupted");
    let mut opened = Vec::new();
    outbox
        .drain(|message| {
            if let Message::Opened { id, scope, .. } = message {
                opened.push((id, scope.0));
            }
            Ok::<_, Interruption>(())
        })
        .unwrap();
    assert_eq!(
        opened,
        [(1, "Named(\"solve\")".into()), (2, "Rung(0)".into())]
    );
}

// An algorithm whose events are not `Send`.
#[derive(Clone, Debug, PartialEq)]
struct Algo;

impl Reports for Algo {
    type Event = Rc<str>;
    fn name(&self) -> &'static str {
        "algo"
    }
}

// The owner's owned, sendable form: same scopes, events as `String`.
#[derive(Clone, Debug, PartialEq)]
struct Sent;

impl Reports for Sent {
    type Event = String;
    fn name(&self) -> &'static str {
        "sent"
    }
}

impl Nests<Algo> for Sent {
    fn scope(_: &Algo) -> Self {
        Sent
    }
    fn event(inner: &Rc<str>) -> String {
        inner.to_string()
    }
}

#[test]
fn a_non_send_vocabulary_forwards_through_an_owned_one() {
    let (recorder, outbox) = Recorder::<Sent>::new();
    let _ = run(Control::new(&(), &recorder), Algo, |call| {
        call.within(Algo, |part| {
            part.event(Level::Info, || Rc::from("x"));
            Ok::<_, Interruption>(())
        })
    });
    assert_eq!(outbox.record().children[0].1.events, ["x"]);
}
