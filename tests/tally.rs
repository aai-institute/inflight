//! Tally: one count over a call, pushed to a closure or polled.

use std::sync::Mutex;

use inflight::{run, ControlRef, Interruption, Reports, Tally};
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
    let _ = run(ControlRef::listening(&tally), CALL, |call| {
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
    let _ = run(ControlRef::listening(&tally), CALL, |call| {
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
    let _ = run(ControlRef::listening(&tally), CALL, |call| {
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
    let _ = run(ControlRef::listening(&tally), CALL, |call| {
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
    let _ = run(ControlRef::listening(&tally), CALL, |call| {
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

#[test]
fn the_calls_own_progress_is_polled_once_per_move() {
    let seen = Mutex::new(Vec::new());
    let progress = Tally::<Named>::new();
    let _ = run(ControlRef::listening(&progress), CALL, |call| {
        call.within(Named("other"), |other| {
            other.progress(5, Some(5));
            Ok::<(), Interruption>(())
        })?;
        call.progress(1, Some(2));
        Ok::<(), Interruption>(())
    });
    seen.lock().unwrap().extend(progress.poll());
    seen.lock().unwrap().extend(progress.poll());
    // The call's own progress stands as reported, completed or not.
    assert_eq!(*seen.lock().unwrap(), [(1, Some(2))]);
}

#[test]
fn summing_adds_the_counted_scopes_at_any_depth() {
    let seen = Mutex::new(Vec::new());
    let progress = Tally::summing(counted);
    let _ = run(ControlRef::listening(&progress), CALL, |call| {
        call.progress(7, Some(7));
        call.within(COUNTED, |counted| {
            counted.progress(3, Some(10));
            Ok::<(), Interruption>(())
        })?;
        call.within(Named("other"), |other| {
            other.within(COUNTED, |counted| {
                counted.progress(1, Some(4));
                Ok::<(), Interruption>(())
            })
        })
    });
    seen.lock().unwrap().extend(progress.poll());
    // A counted scope that completes counts as done.
    assert_eq!(*seen.lock().unwrap(), [(14, Some(14))]);
}

#[test]
fn a_reused_tally_reports_each_calls_own_progress() {
    let seen = Mutex::new(Vec::new());
    let progress = Tally::<Named>::new();
    for done in [1, 2] {
        let _ = run(ControlRef::listening(&progress), CALL, |call| {
            call.progress(done, Some(3));
            Ok::<(), Interruption>(())
        });
        seen.lock().unwrap().extend(progress.poll());
    }
    assert_eq!(*seen.lock().unwrap(), [(1, Some(3)), (2, Some(3))]);
}

#[test]
fn summing_never_counts_the_root() {
    let seen = Mutex::new(Vec::new());
    let progress = Tally::summing(counted);
    let _ = run(ControlRef::listening(&progress), COUNTED, |call| {
        call.progress(7, Some(7));
        call.within(COUNTED, |counted| {
            counted.progress(1, Some(4));
            Ok::<(), Interruption>(())
        })
    });
    seen.lock().unwrap().extend(progress.poll());
    assert_eq!(*seen.lock().unwrap(), [(4, Some(4))]);
}

#[test]
fn a_stated_total_holds_from_the_first_report_as_stages_start() {
    let seen = Mutex::new(Vec::new());
    let progress = Tally::summing(counted).with_total(14);
    let _ = run(ControlRef::listening(&progress), CALL, |call| {
        call.within(COUNTED, |first| {
            first.progress(3, Some(7));
            seen.lock().unwrap().extend(progress.poll());
            Ok::<(), Interruption>(())
        })?;
        call.within(COUNTED, |second| {
            second.progress(2, Some(7));
            seen.lock().unwrap().extend(progress.poll());
            Ok::<(), Interruption>(())
        })
    });
    seen.lock().unwrap().extend(progress.poll());
    assert_eq!(
        *seen.lock().unwrap(),
        [(3, Some(14)), (9, Some(14)), (14, Some(14))]
    );
}

#[test]
fn a_stage_that_ends_where_it_reported_calls_nothing_more() {
    let seen = Mutex::new(Vec::new());
    let progress = Tally::summing(counted);
    let _ = run(ControlRef::listening(&progress), CALL, |call| {
        call.within(COUNTED, |counted| {
            counted.progress(4, Some(4));
            seen.lock().unwrap().extend(progress.poll());
            counted.progress(4, Some(4));
            Ok::<(), Interruption>(())
        })
    });
    // The scope's own last report and its completion both restate (4, 4).
    seen.lock().unwrap().extend(progress.poll());
    assert_eq!(*seen.lock().unwrap(), [(4, Some(4))]);
}

#[test]
fn nothing_is_handed_over_before_a_scope_reports() {
    let seen = Mutex::new(Vec::new());
    let listeners = [
        Tally::<Named>::new(),
        Tally::summing(counted),
        Tally::summing(counted).with_total(9),
    ];
    for progress in &listeners {
        seen.lock().unwrap().extend(progress.poll());
        // A call whose counted scopes, if any, never report.
        let _ = run(ControlRef::listening(progress), CALL, |call| {
            call.within(Named("other"), |_| Ok::<(), Interruption>(()))
        });
        seen.lock().unwrap().extend(progress.poll());
    }
    assert_eq!(*seen.lock().unwrap(), Vec::<(u64, Option<u64>)>::new());
}

#[test]
fn a_new_call_hands_over_nothing_of_the_last_one() {
    let seen = Mutex::new(Vec::new());
    let listeners = [
        Tally::<Named>::new(),
        Tally::summing(counted),
        Tally::summing(counted).with_total(9),
    ];
    for progress in &listeners {
        // A call whose progress no report took.
        let _ = run(ControlRef::listening(progress), CALL, |call| {
            call.progress(2, Some(2));
            call.within(COUNTED, |counted| {
                counted.progress(2, Some(2));
                Ok::<(), Interruption>(())
            })
        });
        // The next call reports nothing.
        let _ = run(ControlRef::listening(progress), CALL, |call| {
            call.within(Named("other"), |_| Ok::<(), Interruption>(()))
        });
        seen.lock().unwrap().extend(progress.poll());
    }
    assert_eq!(*seen.lock().unwrap(), Vec::<(u64, Option<u64>)>::new());
}

#[test]
fn a_report_that_overlaps_the_next_call_hands_over_only_what_calls_reported() {
    let seen = Mutex::new(Vec::new());
    let listeners = [Tally::<Named>::new(), Tally::summing(counted)];
    for progress in &listeners {
        // Reports as fast as it can, not at `interruptible_with`'s 50 ms wakes, so they overlap
        // the calls opening on the other thread.
        std::thread::scope(|threads| {
            let calls = threads.spawn(|| {
                for _ in 0..20_000 {
                    let _ = run(ControlRef::listening(progress), CALL, |call| {
                        call.progress(1, Some(1));
                        call.within(COUNTED, |counted| {
                            counted.progress(1, Some(1));
                            Ok::<(), Interruption>(())
                        })
                    });
                }
            });
            while !calls.is_finished() {
                seen.lock().unwrap().extend(progress.poll());
            }
        });
    }
    let handed = seen.into_inner().unwrap();
    assert!(!handed.is_empty());
    assert!(handed.iter().all(|&now| now == (1, Some(1))), "{handed:?}");
}

#[test]
fn a_first_report_of_nothing_done_is_handed_over() {
    let seen = Mutex::new(Vec::new());
    let progress = Tally::<Named>::new();
    let _ = run(ControlRef::listening(&progress), CALL, |call| {
        call.progress(0, None);
        Ok::<(), Interruption>(())
    });
    seen.lock().unwrap().extend(progress.poll());
    assert_eq!(*seen.lock().unwrap(), [(0, None)]);
}

#[test]
fn a_reused_tally_hears_each_call_that_ends_on_the_same_numbers() {
    let seen = Mutex::new(Vec::new());
    let listeners = [Tally::<Named>::new(), Tally::summing(counted)];
    for progress in &listeners {
        for _ in 0..2 {
            let _ = run(ControlRef::listening(progress), CALL, |call| {
                call.progress(2, Some(2));
                call.within(COUNTED, |counted| {
                    counted.progress(2, Some(2));
                    Ok::<(), Interruption>(())
                })
            });
            seen.lock().unwrap().extend(progress.poll());
        }
    }
    // A summing tally sums each call alone, not the last call's scopes too.
    assert_eq!(*seen.lock().unwrap(), [(2, Some(2)); 4]);
}

#[test]
fn a_call_opened_inside_another_is_the_one_heard() {
    let seen = Mutex::new(Vec::new());
    let progress = Tally::summing(counted);
    let _ = run(ControlRef::listening(&progress), CALL, |call| {
        call.within(COUNTED, |counted| {
            let _ = run(ControlRef::listening(&progress), CALL, |inner| {
                inner.within(COUNTED, |counted| {
                    counted.progress(1, Some(1));
                    Ok::<(), Interruption>(())
                })
            });
            counted.progress(5, Some(5));
            Ok::<(), Interruption>(())
        })
    });
    seen.lock().unwrap().extend(progress.poll());
    assert_eq!(*seen.lock().unwrap(), [(1, Some(1))]);
}

#[test]
fn an_older_call_cannot_add_scopes_after_a_new_call_opens() {
    let seen = Mutex::new(Vec::new());
    let progress = Tally::summing(counted);
    let _ = run(ControlRef::listening(&progress), CALL, |outer| {
        outer.within(COUNTED, |parent| {
            let _ = run(ControlRef::listening(&progress), CALL, |_| {
                Ok::<(), Interruption>(())
            });
            for scope in [outer, parent] {
                scope.within(COUNTED, |child| {
                    child.progress(2, Some(2));
                    Ok::<(), Interruption>(())
                })?;
            }
            Ok::<(), Interruption>(())
        })
    });
    seen.lock().unwrap().extend(progress.poll());
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn an_older_call_cannot_report_after_a_silent_call_opens() {
    let seen = Mutex::new(Vec::new());
    for progress in [Tally::new(), Tally::summing(counted)] {
        let _ = run(ControlRef::listening(&progress), CALL, |outer| {
            outer.within(COUNTED, |counted| {
                let _ = run(ControlRef::listening(&progress), CALL, |_| {
                    Ok::<(), Interruption>(())
                });
                // The new call reused the root slot or cleared all summed slots.
                outer.progress(5, Some(5));
                counted.progress(5, Some(5));
                Ok::<(), Interruption>(())
            })
        });
        seen.lock().unwrap().extend(progress.poll());
        assert!(seen.lock().unwrap().is_empty());
    }
}

#[test]
fn a_stated_total_is_handed_over_whatever_the_scopes_state() {
    for (stated, expected) in [
        (Some(14), [(3, Some(14))].as_slice()),
        (None, &[(3, Some(7)), (3, Some(9))]),
    ] {
        let seen = Mutex::new(Vec::new());
        let mut progress = Tally::summing(counted);
        if let Some(total) = stated {
            progress = progress.with_total(total);
        }
        let _ = run(ControlRef::listening(&progress), CALL, |call| {
            call.within(COUNTED, |counted| {
                counted.progress(3, Some(7));
                seen.lock().unwrap().extend(progress.poll());
                // Only the scope's total moved: a stated total hides it.
                counted.progress(3, Some(9));
                seen.lock().unwrap().extend(progress.poll());
                Err::<(), Interruption>(Interruption::Requested)
            })
        });
        assert_eq!(*seen.lock().unwrap(), expected);
    }
}

#[test]
fn a_stated_total_never_adds_the_scopes_totals() {
    let seen = Mutex::new(Vec::new());
    let progress = Tally::summing(counted).with_total(14);
    let _ = run(ControlRef::listening(&progress), CALL, |call| {
        call.within(COUNTED, |first| {
            first.progress(1, Some(u64::MAX));
            call.within(COUNTED, |second| {
                second.progress(2, Some(1));
                seen.lock().unwrap().extend(progress.poll());
                Err::<(), Interruption>(Interruption::Requested)
            })
        })
    });
    assert_eq!(*seen.lock().unwrap(), [(3, Some(14))]);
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
    let polls = Mutex::new(Vec::new());
    let _ = run(ControlRef::listening(&tally), Fine::Call, |call| {
        for _ in 0..2 {
            call.within(Fine::Part, |part| {
                part.progress(1, Some(3));
                polls.lock().unwrap().extend(tally.poll());
                Ok::<(), Interruption>(())
            })?;
        }
        Ok(())
    });
    polls.lock().unwrap().extend(tally.poll());
    // A part that completes counts as done.
    assert_eq!(
        polls.into_inner().unwrap(),
        [(1, Some(3)), (4, Some(6)), (6, Some(6))]
    );
}

#[test]
fn a_part_that_converged_and_ended_does_not_hide_the_next_part_s_count() {
    let tally = Tally::new();
    let polls = Mutex::new(Vec::new());
    let _ = run(ControlRef::listening(&tally), Fine::Call, |call| {
        call.within(Fine::Part, |part| {
            part.converge(1e-8).estimate(1e-3);
            Ok::<(), Interruption>(())
        })?;
        call.within(Fine::Part, |part| {
            part.progress(3, Some(10));
            polls.lock().unwrap().extend(tally.poll());
            Ok::<(), Interruption>(())
        })
    });
    polls.lock().unwrap().extend(tally.poll());
    assert_eq!(polls.into_inner().unwrap(), [(3, Some(10)), (10, Some(10))]);
}
