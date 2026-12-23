//! Tally: one count over a call, pushed to a closure or polled.

use std::sync::Mutex;

use inflight::{run, Control, Interruption, Tally};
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
            let steps = first.count(7, "steps");
            steps.advance(3);
            steps.advance(0);
            Ok::<(), Interruption>(())
        })?;
        call.within(Named("other"), |_| Ok::<(), Interruption>(()))?;
        call.within(COUNTED, |second| {
            second.count(7, "steps").advance(2);
            Ok::<(), Interruption>(())
        })
    });
    assert_eq!(
        heard.into_inner().unwrap(),
        [0, 3, 7, 9, 14].map(|done| (done, Some(14)))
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
            let steps = stage.count(4000, "steps");
            std::thread::scope(|threads| {
                for _ in 0..4 {
                    threads.spawn(|| (0..1000).for_each(|_| steps.advance(1)));
                }
            });
            Ok::<(), Interruption>(())
        })
    });
    let heard = heard.into_inner().unwrap();
    assert!(heard.windows(2).all(|w| w[0] < w[1]), "done went backwards");
    assert_eq!(heard.last(), Some(&4000));
}

#[cfg(feature = "rayon")]
#[test]
fn a_closure_that_uses_rayon_finishes_and_hears_every_count_once() {
    let heard = std::sync::Arc::new(Mutex::new(Vec::new()));
    let hears = std::sync::Arc::clone(&heard);
    common::count_a_step_inside_a_callback(Tally::new().on_progress(move |done, _| {
        hears.lock().unwrap().push(done);
        rayon::yield_now();
    }));
    assert_eq!(*heard.lock().unwrap(), [0, 1, 2]);
}

#[test]
fn a_poll_hands_over_only_a_count_that_moved() {
    let tally = Tally::summing(counted).with_total(10);
    let polls = Mutex::new(Vec::new());
    let _ = run(Control::listening(&tally), CALL, |call| {
        polls.lock().unwrap().push(tally.poll());
        call.within(COUNTED, |stage| {
            stage.count(10, "steps").advance(4);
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
        let stages = call.count(3, "stages");
        stages.advance(1);
        call.within(COUNTED, |inner| {
            inner.count(5, "steps").complete();
            Ok::<(), Interruption>(())
        })?;
        stages.complete();
        Ok::<(), Interruption>(())
    });
    assert_eq!(
        heard.into_inner().unwrap(),
        [0, 1, 3].map(|done| (done, Some(3)))
    );
}

#[test]
fn an_unknown_total_contributes_what_is_done() {
    let tally = Tally::summing(counted);
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |stage| {
            let rows = stage.count(None, "rows");
            rows.advance(3);
            assert_eq!(tally.poll(), Some((3, Some(3))));
            rows.advance(7);
            assert_eq!(tally.poll(), Some((10, Some(10))));
            rows.complete();
            Ok::<(), Interruption>(())
        })
    });
    assert_eq!(tally.poll(), None, "complete, it ends where it was");
}

// One call whose root and whose counted child each count `done` of `done`.
fn report(tally: &Tally<Named>, done: usize) {
    let _ = run(Control::listening(tally), CALL, |call| {
        call.count(done, "steps").complete();
        call.within(COUNTED, |child| {
            child.count(done, "steps").complete();
            Ok::<_, Interruption>(())
        })
    });
}

#[test]
fn the_calls_own_progress_is_polled_once_per_move() {
    let tally = Tally::new();
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(Named("other"), |other| {
            other.count(5, "steps").complete();
            Ok::<_, Interruption>(())
        })?;
        call.count(2, "steps").advance(1);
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
        call.count(7, "steps").complete();
        call.within(COUNTED, |first| {
            first.count(10, "steps").advance(3);
            Ok::<_, Interruption>(())
        })?;
        call.within(Named("other"), |other| {
            other.within(COUNTED, |second| {
                second.count(4, "steps").advance(1);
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
            let steps = stage.count(4, "steps");
            steps.complete();
            assert_eq!(tally.poll(), Some((4, Some(4))));
            steps.complete();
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
            // A call's count opens at none done, and a poll may meet it there.
            assert!(!heard.is_empty() && heard.iter().all(|now| matches!(now, (0 | 1, Some(1)))));
        });
    }
}

#[test]
fn a_first_report_of_nothing_done_is_handed_over() {
    let tally = Tally::new();
    let _ = run(Control::listening(&tally), CALL, |call| {
        let _ = call.count(None, "steps");
        Ok(())
    });
    assert_eq!(tally.poll(), Some((0, None)));
}

#[test]
fn a_reused_tally_hears_each_call_also_one_that_ends_on_the_same_numbers() {
    for tally in [Tally::new(), Tally::summing(counted)] {
        for done in [1, 2, 2] {
            report(&tally, done);
            let done = done as u64;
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
            child.count(5, "steps").complete();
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
                    scope.count(5, "steps").complete();
                    scope.within(COUNTED, |child| {
                        child.count(2, "steps").complete();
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
                stage.count(7, "steps").advance(3);
                assert_eq!(tally.poll(), Some((3, Some(stated.unwrap_or(7)))));
                stage.within(COUNTED, |later| {
                    let _ = later.count(2, "steps");
                    assert_eq!(tally.poll(), stated.is_none().then_some((3, Some(9))));
                    Err::<(), _>(Interruption::Requested)
                })
            })
        });
    }
}

#[test]
fn a_stated_total_never_adds_the_scopes_totals() {
    let tally = Tally::summing(counted).with_total(14);
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |first| {
            first.count(usize::MAX, "steps");
            call.within(COUNTED, |second| {
                second.count(1, "steps").advance(2);
                assert_eq!(tally.poll(), Some((2, Some(14))));
                Err::<(), _>(Interruption::Requested)
            })
        })
    });
}
