//! The log: lines at or below the threshold, nested by depth, held scopes written whole.

use std::fmt;
use std::sync::Mutex;

use inflight::log::{Bar, Log, Record, Sink};
use inflight::{run, Control, Level, Reports};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Call,
    Part(u32),
    Inner,
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Call => write!(f, "call"),
            Self::Part(k) => write!(f, "part {k}"),
            Self::Inner => write!(f, "inner"),
        }
    }
}

impl Reports for Step {
    type Event = String;
    fn name(&self) -> &'static str {
        "step"
    }
    fn level(&self) -> Level {
        match self {
            Self::Call => Level::Info,
            Self::Part(_) => Level::Debug,
            Self::Inner => Level::Trace,
        }
    }
}

struct Lines(Level, Mutex<Vec<Record>>);

impl Sink for Lines {
    fn threshold(&self) -> Option<Level> {
        Some(self.0)
    }
    fn record(&self, record: Record) {
        self.1.lock().unwrap().push(record);
    }
}

fn texts(sink: Lines) -> Vec<String> {
    let lines = sink.1.into_inner().unwrap();
    lines
        .iter()
        .map(|r| {
            let s = r.to_string();
            // Drop the time a closing states.
            s.split(" in ").next().unwrap().to_string()
        })
        .collect()
}

fn call(threshold: Level) -> Vec<String> {
    let sink = Lines(threshold, Mutex::new(Vec::new()));
    let log = Log::new(&sink).unwrap();
    let outcome = run(Control::listening(&log), Step::Call, |call| {
        call.event_at(Level::Info, || "start".to_string());
        call.within(Step::Part(1), |part| {
            part.event_at(Level::Warn, || "careful".to_string());
            part.within(Step::Inner, |inner| {
                inner.event_at(Level::Trace, || "iteration".to_string());
                Ok::<(), inflight::Interruption>(())
            })
        })
    });
    assert!(outcome.completed().is_some());
    drop(log);
    texts(sink)
}

#[test]
fn a_threshold_keeps_lines_at_or_below_it() {
    assert_eq!(
        call(Level::Info),
        ["call", "  start", "  careful", "step done"]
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
            "    step done",
            "  step done",
            "step done"
        ]
    );
}

#[test]
fn scopes_on_other_threads_come_out_whole() {
    let sink = Lines(Level::Trace, Mutex::new(Vec::new()));
    let log = Log::new(&sink).unwrap();
    let _ = run(Control::listening(&log), Step::Call, |call| {
        std::thread::scope(|s| {
            for k in 0..4 {
                s.spawn(move || {
                    call.within(Step::Part(k), |part| {
                        for i in 0..50 {
                            part.event_at(Level::Debug, || format!("{k}.{i}"));
                            std::thread::yield_now();
                        }
                        Ok::<(), inflight::Interruption>(())
                    })
                });
            }
        });
        Ok(())
    });
    drop(log);
    let lines = texts(sink);
    assert_eq!(lines.len(), 2 + 4 * 52);
    // Each part's 52 lines are contiguous.
    for block in lines[1..lines.len() - 1].chunks(52) {
        let k = block[0].trim().strip_prefix("part ").unwrap().to_string();
        assert!(block[1..51]
            .iter()
            .all(|l| l.trim().starts_with(&format!("{k}."))));
        assert_eq!(block[51].trim(), "step done");
    }
}

#[test]
fn an_event_below_the_threshold_is_never_built() {
    let sink = Lines(Level::Info, Mutex::new(Vec::new()));
    let log = Log::new(&sink).unwrap();
    let _ = run(Control::listening(&log), Step::Call, |call| {
        call.event_at(Level::Debug, || unreachable!("built below the threshold"));
        Ok(())
    });
}

struct Bars(Mutex<Vec<Bar>>);

impl Sink for Bars {
    fn threshold(&self) -> Option<Level> {
        Some(Level::Info)
    }
    fn record(&self, _: Record) {}
    fn draws_bars(&self) -> bool {
        true
    }
    fn bar(&self, _: u64, bar: Bar) {
        self.0.lock().unwrap().push(bar);
    }
}

// Two hidden runs report under a shown scope, the second starting lower: its bar shows the runs'
// progress and never moves back.
fn bars(own: bool) -> Vec<Bar> {
    let sink = Bars(Mutex::new(Vec::new()));
    let log = Log::new(&sink).unwrap();
    let _ = run(Control::listening(&log), Step::Call, |call| {
        if own {
            call.progress(0, Some(2));
        }
        for done in [[3, 6], [2, 9]] {
            call.within(Step::Inner, |inner| {
                for &d in &done {
                    inner.progress(d, Some(10));
                    // Counted by the scope above it, which reports its own: never drawn.
                    inner.within(Step::Inner, |below| {
                        below.progress(1, Some(1_000));
                        Ok::<(), inflight::Interruption>(())
                    })?;
                }
                Ok::<(), inflight::Interruption>(())
            })?;
        }
        Ok(())
    });
    drop(log);
    sink.0.into_inner().unwrap()
}

#[test]
fn a_hidden_scope_progress_draws_at_the_nearest_bar_without_its_own() {
    let moved = |bars: &[Bar]| -> Vec<u64> {
        bars.iter()
            .filter_map(|b| match b {
                Bar::Moved { done } => Some(*done),
                _ => None,
            })
            .collect()
    };
    let rolled = bars(false);
    assert!(matches!(rolled[0], Bar::Opened { total: 10, .. }));
    assert_eq!(moved(&rolled), [3, 6, 9]);
    let own = bars(true);
    assert!(matches!(own[0], Bar::Opened { total: 2, .. }));
    assert_eq!(moved(&own), [] as [u64; 0]);
}
