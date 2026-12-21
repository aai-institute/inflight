//! A log of a call: its scopes and events as lines a person reads top to bottom, the library's
//! own wording (`Display`) laid out by depth, with the time each scope took, and a row for each
//! scope that is open.
//!
//! Lines from the thread that opened the call's root are written as they happen. A scope opened
//! on another thread, or beside a sibling still open, is held and written whole when it closes,
//! under its own line; siblings appear in the order they closed and never interleave.
//!
//! The rows are the open part of the tree: each scope the threshold reaches has one from its
//! opening to its closing, which shows what the scope itself reports, a count, a convergence, or
//! neither. Nothing is summed.

use std::fmt::{self, Display};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use crate::observe::{lock, Closed, Convergence, Ended, Level, Listen, Opened, Progress, Reports};

#[cfg(feature = "tracing")]
mod spans;
#[cfg(feature = "tracing")]
pub use spans::Spans;

/// What a line of the log is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Line {
    /// A scope opened.
    Opened,
    /// Something reported inside a scope.
    Event,
    /// A scope ended, as it ended, after `elapsed`.
    Closed {
        /// How it ended.
        ended: Ended,
        /// From its start to its end.
        elapsed: Duration,
    },
}

/// One line of the log.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    /// Its level.
    pub level: Level,
    /// When it happened, since the log was made: a held scope's lines are written later.
    pub at: Duration,
    /// How many shown scopes it sits inside.
    pub depth: usize,
    /// What it is.
    pub line: Line,
    /// The library's wording: the scope's or the event's `Display`; a closing's is the scope's
    /// name.
    pub text: String,
}

impl Display for Record {
    /// Indented two spaces a level; a closing says how it ended and its time.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:>7.2} s] ", self.at.as_secs_f64())?;
        write!(f, "{:width$}", "", width = 2 * self.depth)?;
        match self.line {
            Line::Opened | Line::Event => f.write_str(&self.text),
            Line::Closed { ended, elapsed } => {
                write!(f, "{} {} in {}", self.text, how(ended), Seconds(elapsed))
            }
        }
    }
}

// How a scope ended, as its closing line says it.
pub(crate) const fn how(ended: Ended) -> &'static str {
    match ended {
        Ended::Completed => "done",
        Ended::Interrupted(_) => "interrupted",
        Ended::Failed => "failed",
        Ended::Unwound => "unwound",
    }
}

/// A duration as a person reads it: `1.23 s`, `45.6 ms`, `789 µs`.
#[derive(Clone, Copy, Debug)]
pub struct Seconds(pub Duration);

impl Display for Seconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.0.as_secs_f64();
        // The unit its rounded value reaches: 999.96 ms reads `1.00 s`, not `1000.0 ms`.
        match s {
            s if s >= 0.999_95 => write!(f, "{s:.2} s"),
            s if s >= 0.999_5e-3 => write!(f, "{:.1} ms", s * 1e3),
            s => write!(f, "{:.0} µs", s * 1e6),
        }
    }
}

/// A byte count as a person reads it, in the largest binary unit it reaches: `512 B`, `12.3 KiB`,
/// `1.5 GiB`.
#[derive(Clone, Copy, Debug)]
pub struct Bytes(pub usize);

impl Display for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
        if self.0 < 1 << 10 {
            return write!(f, "{} B", self.0);
        }
        let (mut size, mut unit) = (self.0 as f64 / 1024.0, 0);
        // On the value as it is worded, so 1023.96 KiB reads `1.0 MiB`, not `1024.0 KiB`.
        while (size * 10.0).round() >= 10240.0 && unit + 1 < UNITS.len() {
            (size, unit) = (size / 1024.0, unit + 1);
        }
        write!(f, "{size:.1} {}", UNITS[unit])
    }
}

/// A row's change, as a [`Sink`] hears it: first [`Opened`](Bar::Opened), then any number of
/// readings, then [`Closed`](Bar::Closed). A scope may report a count and a convergence both.
#[derive(Clone, Debug, PartialEq)]
pub enum Bar {
    /// A scope the threshold reaches opened: a row for it, until it closes.
    Opened {
        /// The row of the nearest shown scope it sits in.
        parent: Option<u64>,
        /// The scope's level.
        level: Level,
        /// How many shown scopes it sits inside.
        depth: usize,
        /// The scope's wording, as its opening line says it.
        text: String,
    },
    /// The scope's count.
    Count {
        /// Units done.
        done: u64,
        /// Units in all, when known.
        total: Option<u64>,
        /// What a unit is, if the scope said.
        unit: Option<&'static str>,
    },
    /// The scope's convergence, which may go back.
    Converging {
        /// The latest error estimate.
        estimate: f64,
        /// The error it stops at.
        tol: f64,
    },
    /// The scope ended.
    Closed,
}

/// Where a log's lines and rows go: a Python logger and its console.
pub trait Sink: Send + Sync {
    /// One line, in the order the log decided.
    fn record(&self, record: Record);
    /// A row's change, from whichever thread reports it; `id` is the row's alone, among
    /// every row of the process.
    fn bar(&self, _id: u64, _bar: Bar) {}
}

/// A call's log, a listener: each scope and event at or above `threshold` becomes a [`Record`]
/// for the sink, and, with `bars`, each scope at or above it a row while it is open. One log
/// hears one call.
pub struct Log<'k>(Arc<Core<'k>>);

impl<'k> Log<'k> {
    /// A log into `sink`, keeping lines at or above `threshold`; rows only at `Info` and below.
    pub fn new(sink: Arc<dyn Sink + 'k>, threshold: Level, bars: bool) -> Self {
        Self(Core::new(sink, threshold, bars))
    }
}

impl fmt::Debug for Log<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Log")
            .field("threshold", &self.0.threshold)
            .field("bars", &self.0.bars)
            .finish_non_exhaustive()
    }
}

impl<S> Listen<S> for Log<'_>
where
    S: Reports + Display,
    S::Event: Display,
{
    fn open(&self, root: &S) -> Opened<'_, S> {
        let node = Node::root(&self.0, root.level(), || root.to_string());
        Opened::With(Box::new(Heard { node }))
    }
}

// One scope as a `Log` hears it: its node in the layout, whose row shows what the scope reports.
struct Heard<'k> {
    node: Arc<Node<'k>>,
}

impl<S> Listen<S> for Heard<'_>
where
    S: Reports + Display,
    S::Event: Display,
{
    fn open(&self, scope: &S) -> Opened<'_, S> {
        let node = self.node.child(scope.level(), || scope.to_string());
        Opened::With(Box::new(Heard { node }))
    }
    fn counting(&self, unit: &'static str) {
        let _ = self.node.unit.set(unit);
    }
    fn progress(&self, Progress { done, total }: Progress) {
        let unit = self.node.unit.get().copied();
        self.node.draw(Bar::Count { done, total, unit });
    }
    fn converge(&self, Convergence { estimate, tol }: Convergence) {
        if estimate.is_finite() {
            self.node.draw(Bar::Converging { estimate, tol });
        }
    }
    fn hears(&self, level: Level) -> bool {
        level <= self.node.core.threshold
    }
    fn event(&self, level: Level, event: &S::Event) {
        self.node.event(level, || event.to_string());
    }
    fn closed(&self, closed: Closed) {
        self.node.closed(closed);
    }
}

struct Core<'k> {
    sink: Arc<dyn Sink + 'k>,
    threshold: Level,
    bars: bool,
    began: Instant,
    // Held while one record or a held scope's whole block goes to the sink.
    writing: Mutex<()>,
}

impl<'k> Core<'k> {
    fn new(sink: Arc<dyn Sink + 'k>, threshold: Level, bars: bool) -> Arc<Self> {
        Arc::new(Self {
            sink,
            threshold,
            bars: bars && threshold >= Level::Info,
            began: Instant::now(),
            writing: Mutex::new(()),
        })
    }

    fn write(&self, records: impl IntoIterator<Item = Record>) {
        let _writing = lock(&self.writing);
        records.into_iter().for_each(|r| self.sink.record(r));
    }
}

// Where a scope's records go.
enum Out<'k> {
    // Straight to the sink.
    Live,
    // Held until the scope closes, then handed to its parent.
    Held(Mutex<Vec<Record>>),
    // Into the holding of this ancestor: a scope inside a held one, on the held one's thread.
    Into(Arc<Node<'k>>),
}

// A child open now that writes where its parent does: another child opened meanwhile is held, and
// its records wait behind it.
#[derive(Default)]
struct Children {
    direct: bool,
    waiting: Vec<Vec<Record>>,
}

// One scope in a log's layout: where its lines go, and its row.
struct Node<'k> {
    core: Arc<Core<'k>>,
    parent: Option<Arc<Node<'k>>>,
    out: Out<'k>,
    level: Level,
    shown: bool,
    // Of its own line; its children's lines sit one deeper if it is shown.
    depth: usize,
    text: String,
    thread: ThreadId,
    children: Mutex<Children>,
    // Its row, if it is shown and the log draws rows.
    bar: Option<u64>,
    // The row of the nearest shown scope above it.
    above: Option<u64>,
    // What it counts in, once it says.
    unit: OnceLock<&'static str>,
}

impl<'k> Node<'k> {
    fn root(core: &Arc<Core<'k>>, level: Level, text: impl FnOnce() -> String) -> Arc<Self> {
        let node = Arc::new(Self::new(core, None, Out::Live, level, text, 0));
        node.opened();
        node
    }

    fn new(
        core: &Arc<Core<'k>>,
        parent: Option<Arc<Node<'k>>>,
        out: Out<'k>,
        level: Level,
        text: impl FnOnce() -> String,
        depth: usize,
    ) -> Self {
        let shown = level <= core.threshold;
        // One numbering for the process: a sink that draws several calls, at once or through
        // several logs, never hears two rows under one id.
        static NEXT_BAR: AtomicU64 = AtomicU64::new(0);
        let bar = (shown && core.bars).then(|| NEXT_BAR.fetch_add(1, Ordering::Relaxed));
        let above = parent
            .as_ref()
            .and_then(|parent| parent.bar.or(parent.above));
        Self {
            core: Arc::clone(core),
            parent,
            out,
            level,
            shown,
            depth,
            // Only a shown scope's wording is ever written.
            text: if shown { text() } else { String::new() },
            thread: thread::current().id(),
            children: Mutex::new(Children::default()),
            bar,
            above,
            unit: OnceLock::new(),
        }
    }

    // A scope opening inside this one, on the current thread.
    fn child(self: &Arc<Self>, level: Level, text: impl FnOnce() -> String) -> Arc<Self> {
        // It writes where this scope does only on this scope's own thread, and only while no
        // other child does.
        let direct = thread::current().id() == self.thread
            && !std::mem::replace(&mut lock(&self.children).direct, true);
        let out = match &self.out {
            _ if !direct => Out::Held(Mutex::new(Vec::new())),
            Out::Live => Out::Live,
            Out::Held(_) => Out::Into(Arc::clone(self)),
            Out::Into(holder) => Out::Into(Arc::clone(holder)),
        };
        let depth = self.depth + usize::from(self.shown);
        let child = Arc::new(Self::new(
            &self.core,
            Some(Arc::clone(self)),
            out,
            level,
            text,
            depth,
        ));
        child.opened();
        child
    }

    fn opened(&self) {
        if self.shown {
            self.line(self.level, self.depth, Line::Opened, self.text.clone());
        }
        // Its row opens with it, whichever thread it is on: a held scope's lines wait, its row
        // does not.
        if let Some(id) = self.bar {
            let opened = Bar::Opened {
                parent: self.above,
                level: self.level,
                depth: self.depth,
                text: self.text.clone(),
            };
            self.core.sink.bar(id, opened);
        }
    }

    fn event(&self, level: Level, text: impl FnOnce() -> String) {
        if level <= self.core.threshold {
            let depth = self.depth + usize::from(self.shown);
            self.line(level, depth, Line::Event, text());
        }
    }

    fn draw(&self, change: Bar) {
        if let Some(id) = self.bar {
            self.core.sink.bar(id, change);
        }
    }

    fn closed(&self, closed: Closed) {
        self.draw(Bar::Closed);
        if self.shown {
            let line = Line::Closed {
                ended: closed.ended,
                elapsed: closed.elapsed,
            };
            // A closing names its scope; its opening said the rest.
            self.line(self.level, self.depth, line, closed.name.to_string());
        }
        let Some(parent) = &self.parent else { return };
        match &self.out {
            Out::Live | Out::Into(_) => parent.direct_child_closed(),
            Out::Held(held) => parent.adopt(std::mem::take(&mut *lock(held))),
        }
    }

    fn line(&self, level: Level, depth: usize, line: Line, text: String) {
        self.write(vec![Record {
            level,
            at: self.core.began.elapsed(),
            depth,
            line,
            text,
        }]);
    }

    fn write(&self, records: Vec<Record>) {
        match &self.out {
            Out::Live => self.core.write(records),
            Out::Held(held) => lock(held).extend(records),
            Out::Into(holder) => holder.write(records),
        }
    }

    // A held child's records, whole: where this scope writes, once no child that writes there is
    // open. The lock is held until the block is written: a child that opens meanwhile waits for
    // it, so the block does not land inside that child's lines.
    fn adopt(&self, records: Vec<Record>) {
        let mut children = lock(&self.children);
        if children.direct {
            children.waiting.push(records);
        } else {
            self.write(records);
        }
    }

    // The child that wrote where this scope does closed: what waited behind it is written, in the
    // order it closed, before any child that closes from now on.
    fn direct_child_closed(&self) {
        let mut children = lock(&self.children);
        children.direct = false;
        (std::mem::take(&mut children.waiting).into_iter()).for_each(|records| self.write(records));
    }
}

#[cfg(test)]
mod tests {
    use super::{Bytes, Seconds};

    #[test]
    fn a_duration_reads_in_the_unit_its_rounded_value_reaches() {
        let read = |micros| Seconds(std::time::Duration::from_micros(micros)).to_string();
        assert_eq!(read(789), "789 µs");
        assert_eq!(read(45_600), "45.6 ms");
        assert_eq!(read(1_230_000), "1.23 s");
        // Just under a unit, it rounds into the next one.
        assert_eq!(read(999_960), "1.00 s");
        assert_eq!(read(999_949), "999.9 ms");
        assert_eq!(
            Seconds(std::time::Duration::from_nanos(999_600)).to_string(),
            "1.0 ms"
        );
    }

    #[test]
    fn bytes_read_in_the_largest_unit_they_reach() {
        let read = |n| Bytes(n).to_string();
        assert_eq!(read(0), "0 B");
        assert_eq!(read(1023), "1023 B");
        assert_eq!(read(1024), "1.0 KiB");
        assert_eq!(read(675_532), "659.7 KiB");
        assert_eq!(read(3 << 30), "3.0 GiB");
    }

    #[test]
    fn bytes_just_under_a_unit_read_in_the_unit_their_rounded_value_reaches() {
        let read = |n| Bytes(n).to_string();
        assert_eq!(read(1_048_550), "1.0 MiB");
        assert_eq!(read(1_048_524), "1023.9 KiB");
    }
}
