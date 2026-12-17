//! The log: lines at or below the threshold, nested by depth, held scopes written whole.

use std::fmt;
use std::sync::Mutex;

use inflight::log::{Log, Record, Sink};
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
            "  part 1 done",
            "call done"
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
        assert_eq!(block[51].trim(), format!("part {k} done"));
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
