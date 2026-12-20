use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use inflight::{run, ControlRef, Interruption, Limits, Outcome, ProgressCallback, Reports};

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Call,
    Counted,
    Other,
}

impl Reports for Part {
    type Event = ();
    fn name(&self) -> &'static str {
        match self {
            Part::Call => "call",
            Part::Counted => "counted",
            Part::Other => "other",
        }
    }
}

fn seen(py: Python<'_>) -> (Bound<'_, PyAny>, Bound<'_, PyAny>) {
    let seen = py.eval(c"[]", None, None).unwrap();
    let append = seen.getattr("append").unwrap();
    let callback = py
        .eval(
            c"lambda append: lambda done, total: append((done, total))",
            None,
            None,
        )
        .unwrap()
        .call1((append,))
        .unwrap();
    (seen, callback)
}

#[test]
fn a_timeout_must_be_a_duration() {
    Python::initialize();
    Python::attach(|py| {
        let error = Limits::new(Some(-1.0)).unwrap_err();
        assert!(error.is_instance_of::<PyValueError>(py));
    });
}

#[test]
fn a_spent_timeout_interrupts_the_call() {
    let limits = Limits::new(Some(0.0)).unwrap();
    let outcome = run(ControlRef::new(&limits, &()), Part::Call, |call| {
        call.check()
    });
    assert_eq!(
        outcome,
        Outcome::Interrupted {
            reason: Interruption::Deadline,
            residue: ()
        }
    );
}

#[test]
fn the_calls_own_progress_reaches_the_callable_once_per_move() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let progress = ProgressCallback::<Part>::new(Some(callback));
        let _ = run(ControlRef::new(&(), &progress), Part::Call, |call| {
            call.within(Part::Other, |other| {
                other.progress(5, Some(5));
                Ok::<(), Interruption>(())
            })?;
            call.progress(1, Some(2));
            Ok::<(), Interruption>(())
        });
        progress.report(py).unwrap();
        progress.report(py).unwrap();
        // The call's own progress stands as reported, completed or not.
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            [(1, Some(2))]
        );
    });
}

#[test]
fn summing_adds_the_counted_scopes_at_any_depth() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let progress = ProgressCallback::summing(Some(callback), |part| *part == Part::Counted);
        let _ = run(ControlRef::new(&(), &progress), Part::Call, |call| {
            call.progress(7, Some(7));
            call.within(Part::Counted, |counted| {
                counted.progress(3, Some(10));
                Ok::<(), Interruption>(())
            })?;
            call.within(Part::Other, |other| {
                other.within(Part::Counted, |counted| {
                    counted.progress(1, Some(4));
                    Ok::<(), Interruption>(())
                })
            })
        });
        progress.report(py).unwrap();
        // A counted scope that completes counts as done.
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            [(14, Some(14))]
        );
    });
}

#[test]
fn a_reused_callback_reports_each_calls_own_progress() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let progress = ProgressCallback::<Part>::new(Some(callback));
        for done in [1, 2] {
            let _ = run(ControlRef::new(&(), &progress), Part::Call, |call| {
                call.progress(done, Some(3));
                Ok::<(), Interruption>(())
            });
            progress.report(py).unwrap();
        }
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            [(1, Some(3)), (2, Some(3))]
        );
    });
}

#[test]
fn summing_never_counts_the_root() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let progress = ProgressCallback::summing(Some(callback), |part| *part == Part::Counted);
        let _ = run(ControlRef::new(&(), &progress), Part::Counted, |call| {
            call.progress(7, Some(7));
            call.within(Part::Counted, |counted| {
                counted.progress(1, Some(4));
                Ok::<(), Interruption>(())
            })
        });
        progress.report(py).unwrap();
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            [(4, Some(4))]
        );
    });
}

#[test]
fn without_a_callable_nothing_is_called() {
    Python::initialize();
    Python::attach(|py| {
        let progress = ProgressCallback::<Part>::new(None);
        let _ = run(ControlRef::new(&(), &progress), Part::Call, |call| {
            call.progress(1, None);
            Ok::<(), Interruption>(())
        });
        assert!(progress.report(py).is_ok());
    });
}

#[test]
fn a_stated_total_holds_from_the_first_report_as_stages_start() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let progress =
            ProgressCallback::summing(Some(callback), |part| *part == Part::Counted).with_total(14);
        let _ = run(ControlRef::new(&(), &progress), Part::Call, |call| {
            call.within(Part::Counted, |first| {
                first.progress(3, Some(7));
                progress.report(py).unwrap();
                Ok::<(), Interruption>(())
            })?;
            call.within(Part::Counted, |second| {
                second.progress(2, Some(7));
                progress.report(py).unwrap();
                Ok::<(), Interruption>(())
            })
        });
        progress.report(py).unwrap();
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            [(3, Some(14)), (9, Some(14)), (14, Some(14))]
        );
    });
}

#[test]
fn a_stage_that_ends_where_it_reported_calls_nothing_more() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let progress = ProgressCallback::summing(Some(callback), |part| *part == Part::Counted);
        let _ = run(ControlRef::new(&(), &progress), Part::Call, |call| {
            call.within(Part::Counted, |counted| {
                counted.progress(4, Some(4));
                progress.report(py).unwrap();
                counted.progress(4, Some(4));
                Ok::<(), Interruption>(())
            })
        });
        // The scope's own last report and its completion both restate (4, 4).
        progress.report(py).unwrap();
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            [(4, Some(4))]
        );
    });
}

#[test]
fn nothing_is_handed_over_before_a_scope_reports() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let listeners = [
            ProgressCallback::<Part>::new(Some(callback.clone())),
            ProgressCallback::summing(Some(callback.clone()), |part| *part == Part::Counted),
            ProgressCallback::summing(Some(callback), |part| *part == Part::Counted).with_total(9),
        ];
        for progress in &listeners {
            progress.report(py).unwrap();
            // A call whose counted scopes, if any, never report.
            let _ = run(ControlRef::new(&(), progress), Part::Call, |call| {
                call.within(Part::Other, |_| Ok::<(), Interruption>(()))
            });
            progress.report(py).unwrap();
        }
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            Vec::<(u64, Option<u64>)>::new()
        );
    });
}

#[test]
fn a_new_call_hands_over_nothing_of_the_last_one() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let listeners = [
            ProgressCallback::<Part>::new(Some(callback.clone())),
            ProgressCallback::summing(Some(callback.clone()), |part| *part == Part::Counted),
            ProgressCallback::summing(Some(callback), |part| *part == Part::Counted).with_total(9),
        ];
        for progress in &listeners {
            // A call whose progress no report took.
            let _ = run(ControlRef::new(&(), progress), Part::Call, |call| {
                call.progress(2, Some(2));
                call.within(Part::Counted, |counted| {
                    counted.progress(2, Some(2));
                    Ok::<(), Interruption>(())
                })
            });
            // The next call reports nothing.
            let _ = run(ControlRef::new(&(), progress), Part::Call, |call| {
                call.within(Part::Other, |_| Ok::<(), Interruption>(()))
            });
            progress.report(py).unwrap();
        }
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            Vec::<(u64, Option<u64>)>::new()
        );
    });
}

#[test]
fn a_report_that_overlaps_the_next_call_hands_over_only_what_calls_reported() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let listeners = [
            ProgressCallback::<Part>::new(Some(callback.clone())),
            ProgressCallback::summing(Some(callback), |part| *part == Part::Counted),
        ];
        for progress in &listeners {
            // Reports as fast as it can, not at `interruptible_with`'s 50 ms wakes, so they overlap
            // the calls opening on the other thread.
            std::thread::scope(|threads| {
                let calls = threads.spawn(|| {
                    for _ in 0..20_000 {
                        let _ = run(ControlRef::new(&(), progress), Part::Call, |call| {
                            call.progress(1, Some(1));
                            call.within(Part::Counted, |counted| {
                                counted.progress(1, Some(1));
                                Ok::<(), Interruption>(())
                            })
                        });
                    }
                });
                while !calls.is_finished() {
                    progress.report(py).unwrap();
                }
            });
        }
        let handed = seen.extract::<Vec<(u64, Option<u64>)>>().unwrap();
        assert!(!handed.is_empty());
        assert!(handed.iter().all(|&now| now == (1, Some(1))), "{handed:?}");
    });
}

#[test]
fn a_first_report_of_nothing_done_is_handed_over() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let progress = ProgressCallback::<Part>::new(Some(callback));
        let _ = run(ControlRef::new(&(), &progress), Part::Call, |call| {
            call.progress(0, None);
            Ok::<(), Interruption>(())
        });
        progress.report(py).unwrap();
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            [(0, None)]
        );
    });
}

#[test]
fn a_reused_callback_hears_each_call_that_ends_on_the_same_numbers() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let listeners = [
            ProgressCallback::<Part>::new(Some(callback.clone())),
            ProgressCallback::summing(Some(callback), |part| *part == Part::Counted),
        ];
        for progress in &listeners {
            for _ in 0..2 {
                let _ = run(ControlRef::new(&(), progress), Part::Call, |call| {
                    call.progress(2, Some(2));
                    call.within(Part::Counted, |counted| {
                        counted.progress(2, Some(2));
                        Ok::<(), Interruption>(())
                    })
                });
                progress.report(py).unwrap();
            }
        }
        // A summing callback sums each call alone, not the last call's scopes too.
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            [(2, Some(2)); 4]
        );
    });
}

#[test]
fn a_call_opened_inside_another_is_the_one_heard() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let progress = ProgressCallback::summing(Some(callback), |part| *part == Part::Counted);
        let _ = run(ControlRef::new(&(), &progress), Part::Call, |call| {
            call.within(Part::Counted, |counted| {
                let _ = run(ControlRef::new(&(), &progress), Part::Call, |inner| {
                    inner.within(Part::Counted, |counted| {
                        counted.progress(1, Some(1));
                        Ok::<(), Interruption>(())
                    })
                });
                counted.progress(5, Some(5));
                Ok::<(), Interruption>(())
            })
        });
        progress.report(py).unwrap();
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            [(1, Some(1))]
        );
    });
}

#[test]
fn an_older_call_cannot_add_scopes_after_a_new_call_opens() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let progress = ProgressCallback::summing(Some(callback), |part| *part == Part::Counted);
        let _ = run(ControlRef::new(&(), &progress), Part::Call, |outer| {
            outer.within(Part::Counted, |parent| {
                let _ = run(ControlRef::new(&(), &progress), Part::Call, |_| {
                    Ok::<(), Interruption>(())
                });
                for scope in [outer, parent] {
                    scope.within(Part::Counted, |child| {
                        child.progress(2, Some(2));
                        Ok::<(), Interruption>(())
                    })?;
                }
                Ok::<(), Interruption>(())
            })
        });
        progress.report(py).unwrap();
        assert!(seen.is_empty().unwrap());
    });
}

#[test]
fn an_older_call_cannot_report_after_a_silent_call_opens() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        for progress in [
            ProgressCallback::new(Some(callback.clone())),
            ProgressCallback::summing(Some(callback), |part| *part == Part::Counted),
        ] {
            let _ = run(ControlRef::new(&(), &progress), Part::Call, |outer| {
                outer.within(Part::Counted, |counted| {
                    let _ = run(ControlRef::new(&(), &progress), Part::Call, |_| {
                        Ok::<(), Interruption>(())
                    });
                    // The new call reused the root slot or cleared all summed slots.
                    outer.progress(5, Some(5));
                    counted.progress(5, Some(5));
                    Ok::<(), Interruption>(())
                })
            });
            progress.report(py).unwrap();
            assert!(seen.is_empty().unwrap());
        }
    });
}

#[test]
fn a_stated_total_is_handed_over_whatever_the_scopes_state() {
    Python::initialize();
    Python::attach(|py| {
        for (stated, expected) in [
            (Some(14), [(3, Some(14))].as_slice()),
            (None, &[(3, Some(7)), (3, Some(9))]),
        ] {
            let (seen, callback) = seen(py);
            let mut progress =
                ProgressCallback::summing(Some(callback), |part| *part == Part::Counted);
            if let Some(total) = stated {
                progress = progress.with_total(total);
            }
            let _ = run(ControlRef::new(&(), &progress), Part::Call, |call| {
                call.within(Part::Counted, |counted| {
                    counted.progress(3, Some(7));
                    progress.report(py).unwrap();
                    // Only the scope's total moved: a stated total hides it.
                    counted.progress(3, Some(9));
                    progress.report(py).unwrap();
                    Err::<(), Interruption>(Interruption::Requested)
                })
            });
            assert_eq!(seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(), expected);
        }
    });
}

#[test]
fn a_stated_total_never_adds_the_scopes_totals() {
    Python::initialize();
    Python::attach(|py| {
        let (seen, callback) = seen(py);
        let progress =
            ProgressCallback::summing(Some(callback), |part| *part == Part::Counted).with_total(14);
        let _ = run(ControlRef::new(&(), &progress), Part::Call, |call| {
            call.within(Part::Counted, |first| {
                first.progress(1, Some(u64::MAX));
                call.within(Part::Counted, |second| {
                    second.progress(2, Some(1));
                    progress.report(py).unwrap();
                    Err::<(), Interruption>(Interruption::Requested)
                })
            })
        });
        assert_eq!(
            seen.extract::<Vec<(u64, Option<u64>)>>().unwrap(),
            [(3, Some(14))]
        );
    });
}
