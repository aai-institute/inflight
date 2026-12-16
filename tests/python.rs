use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use inflight::{run, Control, Interruption, Limits, Outcome, ProgressCallback, Reports};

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
    let outcome = run(Control::new(&limits, &()), Part::Call, |call| call.check());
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
        let _ = run(Control::new(&(), &progress), Part::Call, |call| {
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
        let _ = run(Control::new(&(), &progress), Part::Call, |call| {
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
            let _ = run(Control::new(&(), &progress), Part::Call, |call| {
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
        let _ = run(Control::new(&(), &progress), Part::Counted, |call| {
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
        let _ = run(Control::new(&(), &progress), Part::Call, |call| {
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
        let _ = run(Control::new(&(), &progress), Part::Call, |call| {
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
        let _ = run(Control::new(&(), &progress), Part::Call, |call| {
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
