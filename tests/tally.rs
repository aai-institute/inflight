//! Tally: one count over a call, pushed to a closure or polled.

use std::sync::Mutex;

use inflight::{run, Control, Interruption, Reports, Tally};
mod common;
use common::{Named, CALL};

const COUNTED: Named = Named("counted");

fn counted(scope: &Named) -> bool {
    *scope == COUNTED
}

#[test]
fn a_closure_hears_the_summed_stages_against_the_stated_total() {
    let heard = Mutex::new(Vec::new());
    let tally = Tally::summing(counted)
        .with_total(14)
        .on_progress(|done, total| heard.lock().unwrap().push((done, total)));
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |first| {
            first.progress(3, Some(7));
            first.progress(3, Some(7));
            Ok::<(), Interruption>(())
        })?;
        call.within(Named("other"), |_| Ok::<(), Interruption>(()))?;
        call.within(COUNTED, |second| {
            second.progress(2, Some(7));
            Ok::<(), Interruption>(())
        })
    });
    assert_eq!(
        heard.into_inner().unwrap(),
        [(3, Some(14)), (7, Some(14)), (9, Some(14)), (14, Some(14))]
    );
}

#[test]
fn counts_from_many_threads_arrive_in_order_and_end_at_the_total() {
    let heard = Mutex::new(Vec::new());
    let tally = Tally::summing(counted)
        .with_total(4000)
        .on_progress(|done, _| heard.lock().unwrap().push(done));
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |stage| {
            std::thread::scope(|threads| {
                for _ in 0..4 {
                    threads.spawn(|| (0..1000).for_each(|_| stage.advance(1, Some(4000))));
                }
            });
            Ok::<(), Interruption>(())
        })
    });
    let heard = heard.into_inner().unwrap();
    assert!(heard.windows(2).all(|w| w[0] < w[1]), "done went backwards");
    assert_eq!(heard.last(), Some(&4000));
}

#[test]
fn a_poll_hands_over_only_a_count_that_moved() {
    let tally = Tally::summing(counted).with_total(10);
    let polls = Mutex::new(Vec::new());
    let _ = run(Control::listening(&tally), CALL, |call| {
        polls.lock().unwrap().push(tally.poll());
        call.within(COUNTED, |stage| {
            stage.progress(4, Some(10));
            polls.lock().unwrap().push(tally.poll());
            polls.lock().unwrap().push(tally.poll());
            Ok::<(), Interruption>(())
        })
    });
    polls.lock().unwrap().push(tally.poll());
    assert_eq!(
        polls.into_inner().unwrap(),
        [None, Some((4, Some(10))), None, Some((10, Some(10)))]
    );
}

#[test]
fn a_tally_without_a_predicate_hears_the_calls_own_progress() {
    let heard = Mutex::new(Vec::new());
    let tally = Tally::new().on_progress(|done, total| heard.lock().unwrap().push((done, total)));
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.progress(1, Some(3));
        call.within(COUNTED, |inner| {
            inner.progress(5, Some(5));
            Ok::<(), Interruption>(())
        })?;
        call.progress(3, Some(3));
        Ok::<(), Interruption>(())
    });
    assert_eq!(heard.into_inner().unwrap(), [(1, Some(3)), (3, Some(3))]);
}

#[test]
fn an_unknown_total_contributes_done_until_the_scope_reports_a_total() {
    let tally = Tally::summing(counted);
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |stage| {
            stage.progress(3, None);
            assert_eq!(tally.poll(), Some((3, Some(3))));
            stage.progress(3, Some(10));
            assert_eq!(tally.poll(), Some((3, Some(10))));
            Ok::<(), Interruption>(())
        })
    });
    assert_eq!(tally.poll(), Some((10, Some(10))));
}

// One call whose root and whose counted child each report `done` of `done`.
fn report(tally: &Tally<Named>, done: u64) {
    let _ = run(Control::listening(tally), CALL, |call| {
        call.progress(done, Some(done));
        call.within(COUNTED, |child| {
            child.progress(done, Some(done));
            Ok::<_, Interruption>(())
        })
    });
}

#[test]
fn the_calls_own_progress_is_polled_once_per_move() {
    let tally = Tally::new();
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(Named("other"), |other| {
            other.progress(5, Some(5));
            Ok::<_, Interruption>(())
        })?;
        call.progress(1, Some(2));
        Ok(())
    });
    // The call's own progress stands as reported, completed or not.
    assert_eq!(tally.poll(), Some((1, Some(2))));
    assert_eq!(tally.poll(), None);
}

#[test]
fn summing_counts_completed_children_at_any_depth_and_never_the_root() {
    let tally = Tally::summing(counted);
    let _ = run(Control::listening(&tally), COUNTED, |call| {
        call.progress(7, Some(7));
        call.within(COUNTED, |first| {
            first.progress(3, Some(10));
            Ok::<_, Interruption>(())
        })?;
        call.within(Named("other"), |other| {
            other.within(COUNTED, |second| {
                second.progress(1, Some(4));
                Ok::<_, Interruption>(())
            })
        })
    });
    assert_eq!(tally.poll(), Some((14, Some(14))));
}

#[test]
fn a_stage_that_ends_where_it_reported_calls_nothing_more() {
    let tally = Tally::summing(counted);
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |stage| {
            stage.progress(4, Some(4));
            assert_eq!(tally.poll(), Some((4, Some(4))));
            stage.progress(4, Some(4));
            Ok::<_, Interruption>(())
        })
    });
    assert_eq!(tally.poll(), None);
}

#[test]
fn a_call_that_reports_nothing_hands_over_nothing_of_the_last_one() {
    for tally in [
        Tally::new(),
        Tally::summing(counted),
        Tally::summing(counted).with_total(9),
    ] {
        assert_eq!(tally.poll(), None);
        for previous in [None, Some(2)] {
            if let Some(done) = previous {
                report(&tally, done);
            }
            let _ = run(Control::listening(&tally), CALL, |call| {
                call.within(Named("other"), |_| Ok::<_, Interruption>(()))
            });
            assert_eq!(tally.poll(), None);
        }
    }
}

#[test]
fn a_poll_that_overlaps_the_next_call_hands_over_only_what_calls_reported() {
    for tally in [Tally::new(), Tally::summing(counted)] {
        std::thread::scope(|threads| {
            let calls = threads.spawn(|| {
                for _ in 0..20_000 {
                    report(&tally, 1);
                }
            });
            // Polls as fast as it can, so they overlap the calls opening on the other thread.
            let mut heard = Vec::new();
            while !calls.is_finished() {
                heard.extend(tally.poll());
            }
            heard.extend(tally.poll());
            assert!(!heard.is_empty() && heard.iter().all(|&now| now == (1, Some(1))));
        });
    }
}

#[test]
fn a_first_report_of_nothing_done_is_handed_over() {
    let tally = Tally::new();
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.progress(0, None);
        Ok(())
    });
    assert_eq!(tally.poll(), Some((0, None)));
}

#[test]
fn a_reused_tally_hears_each_call_also_one_that_ends_on_the_same_numbers() {
    for tally in [Tally::new(), Tally::summing(counted)] {
        for done in [1, 2, 2] {
            report(&tally, done);
            assert_eq!(tally.poll(), Some((done, Some(done))));
        }
    }
}

#[test]
fn a_call_opened_inside_another_is_the_one_heard() {
    let tally = Tally::summing(counted);
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |child| {
            report(&tally, 1);
            child.progress(5, Some(5));
            Ok::<_, Interruption>(())
        })
    });
    assert_eq!(tally.poll(), Some((1, Some(1))));
}

#[test]
fn an_older_call_cannot_report_or_add_scopes_after_a_silent_call_opens() {
    for tally in [Tally::new(), Tally::summing(counted)] {
        let _ = run(Control::listening(&tally), CALL, |outer| {
            outer.within(COUNTED, |parent| {
                // The new call reuses the root's slot and clears every summed one.
                let _ = run(Control::listening(&tally), CALL, |_| Ok(()));
                for scope in [outer, parent] {
                    scope.progress(5, Some(5));
                    scope.within(COUNTED, |child| {
                        child.progress(2, Some(2));
                        Ok::<_, Interruption>(())
                    })?;
                }
                Ok::<_, Interruption>(())
            })
        });
        assert_eq!(tally.poll(), None);
    }
}

#[test]
fn a_stated_total_is_handed_over_whatever_the_scopes_state() {
    for stated in [None, Some(14)] {
        let mut tally = Tally::summing(counted);
        if let Some(total) = stated {
            tally = tally.with_total(total);
        }
        let _ = run(Control::listening(&tally), CALL, |call| {
            call.within(COUNTED, |stage| {
                stage.progress(3, Some(7));
                assert_eq!(tally.poll(), Some((3, Some(stated.unwrap_or(7)))));
                stage.progress(3, Some(9));
                assert_eq!(tally.poll(), stated.is_none().then_some((3, Some(9))));
                Err::<(), _>(Interruption::Requested)
            })
        });
    }
}

#[test]
fn a_stated_total_never_adds_the_scopes_totals() {
    let tally = Tally::summing(counted).with_total(14);
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |first| {
            first.progress(1, Some(u64::MAX));
            call.within(COUNTED, |second| {
                second.progress(2, Some(1));
                assert_eq!(tally.poll(), Some((3, Some(14))));
                Err::<(), _>(Interruption::Requested)
            })
        })
    });
}

#[derive(Clone, Debug, PartialEq)]
enum Fine {
    Call,
    Part,
}

impl Reports for Fine {
    type Event = ();
    fn name(&self) -> &'static str {
        "fine"
    }
    fn level(&self) -> inflight::Level {
        match self {
            Fine::Call => inflight::Level::Info,
            Fine::Part => inflight::Level::Debug,
        }
    }
}

#[test]
fn a_call_that_does_not_count_is_counted_by_its_parts() {
    let tally = Tally::new();
    let mut polls = Vec::new();
    let _ = run(Control::listening(&tally), Fine::Call, |call| {
        for _ in 0..2 {
            call.within(Fine::Part, |part| {
                part.progress(1, Some(3));
                polls.extend(tally.poll());
                Ok::<(), Interruption>(())
            })?;
        }
        Ok(())
    });
    polls.extend(tally.poll());
    // A part that completes counts as done.
    assert_eq!(polls, [(1, Some(3)), (4, Some(6)), (6, Some(6))]);
}

#[test]
fn a_part_that_converged_and_ended_does_not_hide_the_next_part_s_count() {
    let tally = Tally::new();
    let mut polls = Vec::new();
    let _ = run(Control::listening(&tally), Fine::Call, |call| {
        call.within(Fine::Part, |part| {
            part.converge(1e-8).estimate(1e-3);
            Ok::<(), Interruption>(())
        })?;
        call.within(Fine::Part, |part| {
            part.progress(3, Some(10));
            polls.extend(tally.poll());
            Ok::<(), Interruption>(())
        })
    });
    polls.extend(tally.poll());
    assert_eq!(polls, [(3, Some(10)), (10, Some(10))]);
}
