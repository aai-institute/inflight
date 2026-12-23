//! The log: lines at or above the threshold, nested by depth, held scopes written whole, and a
//! row for each shown scope while it is open.

use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

#[cfg(feature = "rayon")]
mod common;

use inflight::log::{Bar, Log, Record, Sink};
use inflight::{run, Control, Convergence, Interruption, Level, Progress, Reports, Scope};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Call,
    Phase,
    Part(u32),
    Inner,
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Call => write!(f, "call"),
            Self::Phase => write!(f, "phase: 2 parts"),
            Self::Part(k) => write!(f, "part {k}"),
            Self::Inner => write!(f, "inner"),
        }
    }
}

impl Reports for Step {
    type Event = String;
    fn name(&self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Phase => "phase",
            Self::Part(_) => "part",
            Self::Inner => "inner",
        }
    }
    fn level(&self) -> Level {
        match self {
            Self::Call | Self::Phase => Level::Info,
            Self::Part(_) => Level::Debug,
            Self::Inner => Level::Trace,
        }
    }
}

#[derive(Default)]
struct Lines(Mutex<Vec<Record>>);

impl Sink for Lines {
    fn record(&self, record: Record) {
        self.0.lock().unwrap().push(record);
    }
}

fn texts(sink: &Lines) -> Vec<String> {
    let lines = sink.0.lock().unwrap();
    lines
        .iter()
        // Without the time it happened at, and the time a closing states.
        .map(|r| {
            let line = r.to_string();
            let (_, said) = line.split_once("] ").expect("a line starts with its time");
            said.split(" in ").next().unwrap().to_string()
        })
        .collect()
}

type Body<'b> = &'b (dyn Fn(&Scope<'_, Step>) -> Result<(), Interruption> + Sync);

// The lines of a call that runs `body`, logged down to `threshold`.
fn lines(threshold: Level, body: Body<'_>) -> Vec<String> {
    let sink = Arc::new(Lines::default());
    let log = Log::new(sink.clone(), threshold, false);
    let _ = run(Control::listening(&log), Step::Call, body);
    texts(&sink)
}

fn call(threshold: Level) -> Vec<String> {
    lines(threshold, &|call| {
        call.event(Level::Info, || "start".to_string());
        call.within(Step::Part(1), |part| {
            part.event(Level::Warn, || "careful".to_string());
            part.within(Step::Inner, |inner| {
                inner.event(Level::Trace, || "iteration".to_string());
                Ok(())
            })
        })
    })
}

#[test]
fn a_threshold_keeps_lines_at_or_above_it_and_a_hidden_scope_s_warning() {
    assert_eq!(
        call(Level::Info),
        ["call", "  start", "  careful", "call done"]
    );
    assert_eq!(
        call(Level::Trace),
        [
            "call",
            "  start",
            "  part 1",
            "    careful",
            "    inner",
            "      iteration",
            "    inner done",
            "  part done",
            "call done"
        ]
    );
}

#[test]
fn scopes_on_other_threads_come_out_whole() {
    let lines = lines(Level::Trace, &|call| {
        std::thread::scope(|s| {
            for k in 0..4 {
                s.spawn(move || {
                    call.within(Step::Part(k), |part| {
                        for i in 0..50 {
                            part.event(Level::Debug, || format!("{k}.{i}"));
                            std::thread::yield_now();
                        }
                        Ok::<(), Interruption>(())
                    })
                });
            }
        });
        Ok(())
    });
    assert_eq!(lines.len(), 2 + 4 * 52);
    // Each part's 52 lines are contiguous.
    for block in lines[1..lines.len() - 1].chunks(52) {
        let k = block[0].trim().strip_prefix("part ").unwrap().to_string();
        assert!(block[1..51]
            .iter()
            .all(|l| l.trim().starts_with(&format!("{k}."))));
        assert_eq!(block[51].trim(), "part done");
    }
}

#[test]
fn a_part_closing_as_a_sibling_opens_is_not_written_inside_it() {
    const PARTS: u32 = 5000;
    let lines = lines(Level::Debug, &|call| {
        std::thread::scope(|s| {
            let parts = s.spawn(|| {
                for k in 0..PARTS {
                    let _ = call.within(Step::Part(k), |_| Ok::<(), Interruption>(()));
                }
            });
            // Phases open and close here for as long as parts do there.
            while !parts.is_finished() {
                let _ = call.within(Step::Phase, |_| Ok::<(), Interruption>(()));
            }
        });
        Ok(())
    });
    let blocks: Vec<_> = lines[1..lines.len() - 1].chunks(2).collect();
    for block in &blocks {
        let [opened, closed] = block else {
            panic!("a block without its closing: {block:?}")
        };
        match closed.trim() {
            "phase done" => assert_eq!(opened.trim(), "phase: 2 parts"),
            "part done" => assert!(opened.trim().starts_with("part "), "{block:?}"),
            other => panic!("a block closed by {other:?}"),
        }
    }
    let parts = blocks.iter().filter(|b| b[1].trim() == "part done").count();
    assert_eq!(parts, PARTS as usize);
}

#[derive(Default)]
struct Bars(Mutex<Vec<(u64, Bar)>>);

impl Sink for Bars {
    fn record(&self, _: Record) {}
    fn bar(&self, id: u64, bar: Bar) {
        self.0.lock().unwrap().push((id, bar));
    }
}

// The rows' changes of a call that runs `body`, logged down to `threshold`.
fn rows(
    threshold: Level,
    body: impl FnOnce(&Scope<'_, Step>) -> Result<(), Interruption>,
) -> Vec<(u64, Bar)> {
    let sink = Arc::new(Bars::default());
    let log = Log::new(sink.clone(), threshold, true);
    let _ = run(Control::listening(&log), Step::Call, body);
    let rows = sink.0.lock().unwrap().clone();
    rows
}

// Each row's opening: its id, its parent's, its depth and its wording.
fn opened(rows: &[(u64, Bar)]) -> Vec<(u64, Option<u64>, usize, &str)> {
    rows.iter()
        .filter_map(|(id, bar)| match bar {
            Bar::Opened {
                parent,
                depth,
                text,
                ..
            } => Some((*id, *parent, *depth, text.as_str())),
            _ => None,
        })
        .collect()
}

#[test]
fn each_scope_the_threshold_reaches_has_a_row_from_its_opening_to_its_closing() {
    let rows = rows(Level::Info, |call| {
        call.within(Step::Phase, |phase| {
            // Below the threshold: no line, no row.
            phase.within(Step::Part(0), |_| Ok(()))
        })
    });
    let opened = opened(&rows);
    let (call, phase) = (opened[0].0, opened[1].0);
    assert_eq!(
        opened,
        [
            (call, None, 0, "call"),
            (phase, Some(call), 1, "phase: 2 parts")
        ]
    );
    // A scope that reports nothing still has its row: it opens, and it closes.
    assert_eq!(
        rows[2..],
        [(phase, Bar::Closed), (call, Bar::Closed)],
        "{rows:?}"
    );
}

#[test]
fn a_row_shows_what_its_own_scope_reports_and_nothing_is_summed() {
    let body = |call: &Scope<'_, Step>| {
        for done in [3, 6] {
            call.within(Step::Part(0), |part| {
                part.count(10, "steps").advance(done);
                Ok(())
            })?;
        }
        Ok(())
    };
    // The parts are below the threshold: their counts reach no row, the call's least of all.
    let coarse = rows(Level::Info, body);
    assert!(coarse.iter().all(|(_, bar)| !matches!(bar, Bar::Count(_))));
    // Shown, each part's count is its own row's.
    let fine = rows(Level::Debug, body);
    let parts: Vec<u64> = opened(&fine)[1..].iter().map(|row| row.0).collect();
    let counts: Vec<(u64, u64)> = fine
        .iter()
        .filter_map(|(id, bar)| match bar {
            Bar::Count(count) => Some((*id, count.done)),
            _ => None,
        })
        .collect();
    assert_eq!(
        counts,
        [(parts[0], 0), (parts[0], 3), (parts[1], 0), (parts[1], 6)]
    );
}

#[test]
fn a_count_carries_its_unit_and_a_convergence_its_values_as_reported() {
    let rows = rows(Level::Info, |call| {
        let items = call.count(2, "items");
        let target = call.converge(1e-8);
        // A convergence may go back; one that is not a number is not shown.
        [1.0, 1e-4, 1e-2, f64::NAN, 1e-8]
            .into_iter()
            .for_each(|estimate| target.estimate(estimate));
        items.advance(2);
        Ok(())
    });
    let count = |done| {
        Bar::Count(Progress {
            done,
            total: Some(2),
            unit: "items",
        })
    };
    let converging = |estimate| {
        Bar::Converging(Convergence {
            estimate,
            tol: 1e-8,
        })
    };
    let readings: Vec<Bar> = (rows[1..rows.len() - 1].iter())
        .map(|(_, bar)| bar.clone())
        .collect();
    assert_eq!(
        readings,
        [
            count(0),
            converging(1.0),
            converging(1e-4),
            converging(1e-2),
            converging(1e-8),
            count(2)
        ]
    );
}

#[test]
fn a_row_under_a_hidden_scope_sits_under_the_nearest_shown_one() {
    let rows = rows(Level::Info, |call| {
        call.within(Step::Part(0), |part| part.within(Step::Phase, |_| Ok(())))
    });
    let opened = opened(&rows);
    assert_eq!(
        opened[1],
        (opened[1].0, Some(opened[0].0), 1, "phase: 2 parts")
    );
}

// A part on a worker thread whose own parts run on that thread and on another one.
#[test]
fn inside_a_held_scope_a_sibling_from_another_thread_waits_for_the_open_one() {
    let lines = lines(Level::Trace, &|call| {
        std::thread::scope(|threads| {
            threads.spawn(|| {
                call.within(Step::Part(0), |held| {
                    held.within(Step::Inner, |first| {
                        first.event(Level::Trace, || "first".to_string());
                        // Opened and closed on another thread while the first is open.
                        std::thread::scope(|threads| {
                            threads.spawn(|| {
                                held.within(Step::Inner, |second| {
                                    second.event(Level::Trace, || "second".to_string());
                                    Ok::<(), Interruption>(())
                                })
                            });
                        });
                        first.event(Level::Trace, || "first again".to_string());
                        Ok::<(), Interruption>(())
                    })
                })
            });
        });
        Ok(())
    });
    assert_eq!(
        lines,
        [
            "call",
            "  part 0",
            "    inner",
            "      first",
            "      first again",
            "    inner done",
            "    inner",
            "      second",
            "    inner done",
            "  part done",
            "call done",
        ]
    );
}

#[test]
fn a_scope_whose_wording_panics_takes_no_other_scope_s_lines_with_it() {
    #[derive(Clone, Copy)]
    struct Worded(Option<&'static str>);
    impl fmt::Display for Worded {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0.expect("no wording"))
        }
    }
    impl Reports for Worded {
        type Event = String;
        fn name(&self) -> &'static str {
            "part"
        }
    }
    let sink = Arc::new(Lines::default());
    let log = Log::new(sink.clone(), Level::Info, false);
    let _ = run(Control::listening(&log), Worded(Some("call")), |call| {
        let part = |scope| call.within(scope, |_| Ok::<(), Interruption>(()));
        assert!(catch_unwind(AssertUnwindSafe(|| part(Worded(None)))).is_err());
        part(Worded(Some("next")))
    });
    assert_eq!(texts(&sink), ["call", "  next", "  part done", "part done"]);
}

// A sink that panics, once it has kept them, at the lines and rows that `at` names: a line as it
// reads, a row as `row <text>` when it opens and `row <text> done` when it closes.
struct Panics {
    lines: Lines,
    // Of the rows open now.
    rows: Mutex<Vec<(u64, String)>>,
    at: &'static [&'static str],
}

impl Panics {
    fn heard(&self, what: &str) {
        if self.at.contains(&what) {
            panic!("{what}");
        }
    }
}

impl Sink for Panics {
    fn record(&self, record: Record) {
        self.lines.record(record);
        let last = texts(&self.lines).pop();
        self.heard(last.unwrap().trim());
    }
    fn bar(&self, id: u64, bar: Bar) {
        let mut rows = self.rows.lock().unwrap();
        let what = match bar {
            Bar::Opened { text, .. } => {
                let what = format!("row {text}");
                rows.push((id, text));
                what
            }
            Bar::Closed => {
                let row = rows.iter().position(|row| row.0 == id);
                let (_, text) = rows.remove(row.expect("a row closes that never opened"));
                format!("row {text} done")
            }
            _ => return,
        };
        drop(rows);
        self.heard(&what);
    }
}

// The lines of a call into a sink that panics at `at`, of which the caller hears the first: a
// phase, with a part on another thread inside its span, and a part after it.
fn lines_past_a_panic(at: &'static [&'static str]) -> Vec<String> {
    let sink = Arc::new(Panics {
        lines: Lines::default(),
        rows: Mutex::default(),
        at,
    });
    let log = Log::new(sink.clone(), Level::Debug, true);
    let _ = run(Control::listening(&log), Step::Call, |call| {
        let part = |k| call.within(Step::Part(k), |_| Ok::<(), Interruption>(()));
        let phase = catch_unwind(AssertUnwindSafe(|| {
            call.within(Step::Phase, |_| {
                std::thread::scope(|s| s.spawn(|| part(0)).join().unwrap())
            })
        }));
        let panic = phase.expect_err("the panic reaches the caller");
        assert_eq!(panic.downcast_ref::<String>().unwrap(), at[0]);
        part(1)
    });
    assert!(sink.rows.lock().unwrap().is_empty(), "a row is left open");
    texts(&sink.lines)
}

#[test]
fn a_sink_that_panics_as_a_scope_closes_still_gets_its_siblings() {
    for at in [
        &["phase done"][..],
        &["row phase: 2 parts done"],
        &["row phase: 2 parts done", "phase done"],
    ] {
        assert_eq!(
            lines_past_a_panic(at),
            [
                "call",
                "  phase: 2 parts",
                "  phase done",
                "  part 0",
                "  part done",
                "  part 1",
                "  part done",
                "call done"
            ],
            "{at:?}"
        );
    }
}

#[test]
fn a_scope_whose_opening_panics_the_sink_is_closed_and_holds_no_sibling() {
    for at in [
        &["phase: 2 parts"][..],
        &["row phase: 2 parts"],
        &["phase: 2 parts", "phase unwound"],
    ] {
        assert_eq!(
            lines_past_a_panic(at),
            [
                "call",
                "  phase: 2 parts",
                "  phase unwound",
                "  part 1",
                "  part done",
                "call done"
            ],
            "{at:?}"
        );
    }
}

// A sink that waits on rayon at each line, which may run a task of the call it logs.
#[cfg(feature = "rayon")]
#[derive(Default)]
struct Yields(Lines);

#[cfg(feature = "rayon")]
impl Sink for Yields {
    fn record(&self, record: Record) {
        self.0.record(record);
        rayon::yield_now();
    }
}

// The lines of a call that runs `body` on a pool of one thread and logs into `Yields`.
#[cfg(feature = "rayon")]
fn lines_yielding(
    body: impl Fn(&Scope<'_, Step>) -> Result<(), Interruption> + Send + 'static,
) -> Vec<String> {
    let sink = Arc::new(Yields::default());
    let to = Arc::clone(&sink);
    common::on_a_pool_of_one(move || {
        let log = Log::new(to, Level::Trace, false);
        let _ = run(Control::listening(&log), Step::Call, body);
    });
    texts(&sink.0)
}

#[cfg(feature = "rayon")]
#[test]
fn a_sink_that_uses_rayon_gets_a_line_reported_while_it_writes_another() {
    let lines = lines_yielding(|call| {
        rayon::scope(|tasks| {
            tasks.spawn(|_| call.event(Level::Info, || "task".to_string()));
            call.event(Level::Info, || "body".to_string());
        });
        Ok(())
    });
    assert_eq!(lines, ["call", "  body", "  task", "call done"]);
}

#[cfg(feature = "rayon")]
#[test]
fn a_sink_that_uses_rayon_gets_held_scopes_whole_while_others_open() {
    let part = |call: &Scope<'_, Step>, k| {
        let _ = call.within(Step::Part(k), |part| {
            part.event(Level::Debug, || format!("inside {k}"));
            Ok::<(), Interruption>(())
        });
    };
    let lines = lines_yielding(move |call| {
        rayon::scope(|tasks| {
            for k in 1..5 {
                tasks.spawn(move |_| part(call, k));
            }
            part(call, 0);
        });
        Ok(())
    });
    // The last spawned runs first; each waits for part 0, or writes whole after it.
    let part = |k| {
        [
            format!("  part {k}"),
            format!("    inside {k}"),
            "  part done".into(),
        ]
    };
    let mut whole = vec!["call".to_string()];
    whole.extend([0, 4, 3, 2, 1].into_iter().flat_map(part));
    whole.push("call done".into());
    assert_eq!(lines, whole);
}
