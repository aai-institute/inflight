//! The log: lines at or above the threshold, nested by depth, held scopes written whole, and bars
//! by the counting rule.

use std::fmt;
use std::sync::{Arc, Mutex};

use inflight::log::{Bar, Log, Record, Sink};
use inflight::{run, ControlRef, Interruption, Level, Reports};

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
        // Without the time a closing states.
        .map(|r| r.to_string().split(" in ").next().unwrap().to_string())
        .collect()
}

fn call(threshold: Level) -> Vec<String> {
    let sink = Arc::new(Lines::default());
    let log = Log::new(sink.clone(), threshold, false);
    let outcome = run(ControlRef::listening(&log), Step::Call, |call| {
        call.event(Level::Info, || "start".to_string());
        call.within(Step::Part(1), |part| {
            part.event(Level::Warn, || "careful".to_string());
            part.within(Step::Inner, |inner| {
                inner.event(Level::Trace, || "iteration".to_string());
                Ok::<(), Interruption>(())
            })
        })
    });
    assert!(outcome.completed().is_some());
    texts(&sink)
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
    let sink = Arc::new(Lines::default());
    let log = Log::new(sink.clone(), Level::Trace, false);
    let _ = run(ControlRef::listening(&log), Step::Call, |call| {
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
    let lines = texts(&sink);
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

// A sink whose "pause" line tells a part on another thread to close, and stays in the write while
// that part closes and comes to wait for it.
struct Pausing {
    lines: Lines,
    close: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl Sink for Pausing {
    fn record(&self, record: Record) {
        let pause = record.text == "pause";
        self.lines.record(record);
        if pause {
            drop(self.close.lock().unwrap().take());
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

#[test]
fn a_part_closing_as_a_sibling_opens_is_not_written_inside_it() {
    for _ in 0..25 {
        let (close, closing) = std::sync::mpsc::channel::<()>();
        let (opened, open) = std::sync::mpsc::channel::<()>();
        let sink = Arc::new(Pausing {
            lines: Lines::default(),
            close: Mutex::new(Some(close)),
        });
        let log = Log::new(sink.clone(), Level::Trace, false);
        let _ = run(ControlRef::listening(&log), Step::Call, |call| {
            std::thread::scope(|s| {
                s.spawn(move || {
                    call.within(Step::Part(0), |part| {
                        part.event(Level::Debug, || "held".to_string());
                        drop(opened);
                        // Until the sink is in its pause.
                        let _ = closing.recv();
                        Ok::<(), Interruption>(())
                    })
                });
                let _ = open.recv();
                call.event(Level::Info, || "pause".to_string());
                call.within(Step::Phase, |phase| {
                    phase.event(Level::Info, || "in the phase".to_string());
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    Ok::<(), Interruption>(())
                })
            })
        });
        let lines = texts(&sink.lines);
        let at = |text: &str| lines.iter().position(|l| l.trim() == text).unwrap();
        let (part, phase) = (at("part 0"), at("phase: 2 parts"));
        assert!(
            part < phase || part > at("phase done"),
            "the part's block sits inside the phase: {lines:#?}"
        );
    }
}

#[test]
fn an_event_below_the_threshold_is_never_built() {
    let log = Log::new(Arc::new(Lines::default()), Level::Info, false);
    let _ = run(ControlRef::listening(&log), Step::Call, |call| {
        call.event(Level::Debug, || unreachable!("built below the threshold"));
        Ok(())
    });
}

#[derive(Default)]
struct Bars(Mutex<Vec<(u64, Bar)>>);

impl Sink for Bars {
    fn record(&self, _: Record) {}
    fn bar(&self, id: u64, bar: Bar) {
        self.0.lock().unwrap().push((id, bar));
    }
}

fn bars(
    body: impl FnOnce(&inflight::Scope<'_, Step>) -> Result<(), Interruption>,
) -> Vec<(u64, Bar)> {
    let sink = Arc::new(Bars::default());
    let log = Log::new(sink.clone(), Level::Info, true);
    let _ = run(ControlRef::listening(&log), Step::Call, body);
    let bars = sink.0.lock().unwrap().clone();
    bars
}

fn counts(bars: &[(u64, Bar)]) -> Vec<(u64, Option<u64>)> {
    bars.iter()
        .filter_map(|(_, bar)| match bar {
            Bar::Count { done, total } => Some((*done, *total)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_bar_sums_its_hidden_parts_each_counted_as_done_once_it_completes() {
    let bars = bars(|call| {
        for done in [[3, 6], [2, 4]] {
            call.within(Step::Part(0), |part| {
                done.iter().for_each(|&d| part.progress(d, Some(10)));
                Ok(())
            })?;
        }
        Ok(())
    });
    assert!(matches!(&bars[0].1, Bar::Opened { name: "call", .. }));
    assert_eq!(
        counts(&bars),
        [
            (3, Some(10)),
            (6, Some(10)),
            (10, Some(10)),
            (12, Some(20)),
            (14, Some(20)),
            (20, Some(20))
        ]
    );
    assert_eq!(bars.last().unwrap().1, Bar::Closed);
}

#[test]
fn a_scope_that_counts_shows_its_own_count_and_not_its_parts() {
    let bars = bars(|call| {
        call.progress(0, Some(2));
        call.within(Step::Part(0), |part| {
            part.progress(5, Some(10));
            part.within(Step::Inner, |inner| {
                inner.converge(1e-8).estimate(1e-3);
                Ok(())
            })
        })?;
        call.progress(1, Some(2));
        Ok(())
    });
    assert_eq!(counts(&bars), [(0, Some(2)), (1, Some(2))]);
    assert!(!bars
        .iter()
        .any(|(_, bar)| matches!(bar, Bar::Converging { .. })));
}

#[test]
fn a_convergence_rises_through_scopes_that_do_not_count_and_may_go_back() {
    let bars = bars(|call| {
        call.within(Step::Part(0), |part| {
            part.within(Step::Inner, |inner| {
                [1.0, 1e-4, 1e-2, 1e-8]
                    .into_iter()
                    .for_each(|e| inner.converge(1e-8).estimate(e));
                Ok(())
            })
        })
    });
    let shares: Vec<f64> = bars
        .iter()
        .filter_map(|(_, bar)| match bar {
            Bar::Converging { share, .. } => Some((share * 100.0).round() / 100.0),
            _ => None,
        })
        .collect();
    assert_eq!(shares, [0.0, 0.5, 0.25, 1.0]);
    let estimates: Vec<f64> = bars
        .iter()
        .filter_map(|(_, bar)| match bar {
            Bar::Converging { estimate, .. } => Some(*estimate),
            _ => None,
        })
        .collect();
    assert_eq!(estimates, [1.0, 1e-4, 1e-2, 1e-8]);
}

#[test]
fn a_phase_at_the_same_level_is_not_a_part_and_draws_its_own_bar() {
    let bars = bars(|call| {
        for phase in 0..2 {
            call.within(Step::Phase, |phase_scope| {
                phase_scope.within(Step::Part(phase), |part| {
                    part.progress(1, Some(1));
                    Ok(())
                })
            })?;
        }
        Ok(())
    });
    // One bar per phase, labelled by its name beside its wording, which the log's line above it
    // says; the call above them draws none.
    let opened: Vec<(&str, &str)> = bars
        .iter()
        .filter_map(|(_, bar)| match bar {
            Bar::Opened { name, text, .. } => Some((*name, text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(opened, [("phase", "phase: 2 parts"); 2]);
}

#[test]
fn parts_counting_on_several_threads_add_up() {
    let bars = bars(|call| {
        std::thread::scope(|s| {
            for k in 0..4 {
                s.spawn(move || {
                    call.within(Step::Part(k), |part| {
                        (0..100).for_each(|_| part.advance(1, Some(100)));
                        Ok::<(), Interruption>(())
                    })
                });
            }
        });
        Ok(())
    });
    assert_eq!(counts(&bars).last(), Some(&(400, Some(400))));
}

// A part on a worker thread whose own parts run on that thread and on another one.
#[test]
fn inside_a_held_scope_a_sibling_from_another_thread_waits_for_the_open_one() {
    let sink = Arc::new(Lines::default());
    let log = Log::new(sink.clone(), Level::Trace, false);
    let _ = run(ControlRef::listening(&log), Step::Call, |call| {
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
        Ok::<(), Interruption>(())
    });
    assert_eq!(
        texts(&sink),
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
