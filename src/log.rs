//! A log of a call: its scopes and events as lines a person reads top to bottom, the library's
//! own wording (`Display`) laid out by depth, with the time each scope took, and a row for each
//! scope that is open.
//!
//! Lines from the thread that opened the call's root are written as they happen, behind any the
//! sink is still at. A scope opened on another thread, or beside a sibling still open, is held and
//! written whole when it closes, after that sibling. What the parent itself reports meanwhile may
//! land between a sibling's lines.

use std::collections::VecDeque;
use std::fmt::{self, Display};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use crate::observe::{
    lock, Closed, Convergence, Ended, Level, Listen, Opened, Progress, Relay, Reports,
};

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
        /// How many shown scopes it sits inside.
        depth: usize,
        /// The scope's wording, as its opening line says it.
        text: String,
    },
    /// The scope's count.
    Count(Progress),
    /// The scope's convergence, which may go back.
    Converging(Convergence),
    /// The scope ended.
    Closed,
}

/// Where a log's lines and rows go: a Python logger and its console. Lines come one at a time, rows
/// from several threads at once. It may use rayon, but reports nothing back into the call.
pub trait Sink: Send + Sync {
    /// One line, in the order the log decided. All come before the call returns.
    ///
    /// One thread at a time hands lines over: its own, and those others report meanwhile, which
    /// queue up without limit while their threads go on. So a slow sink holds one thread up, and
    /// a panic unwinds through that thread, once the queue is empty, whichever reported the line;
    /// if that thread is unwinding already, it is swallowed.
    fn record(&self, record: Record);
    /// A row's change, from whichever thread reports it; `id` is the row's alone, among
    /// every row of the process. Rows do not queue: one may open, and even close, before its
    /// scope's opening line comes.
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
        let node = Node::new(&self.0, None, root);
        Opened::With(Box::new(node))
    }
}

// One scope as a `Log` hears it: its node in the layout, whose row shows what the scope reports.
impl<S> Listen<S> for Arc<Node<'_>>
where
    S: Reports + Display,
    S::Event: Display,
{
    fn open(&self, scope: &S) -> Opened<'_, S> {
        let node = Node::new(&self.core, Some(self), scope);
        Opened::With(Box::new(node))
    }
    fn progress(&self, progress: Progress) {
        self.draw(Bar::Count(progress));
    }
    fn converge(&self, convergence: Convergence) {
        if convergence.estimate.is_finite() {
            self.draw(Bar::Converging(convergence));
        }
    }
    fn hears(&self, level: Level) -> bool {
        level <= self.core.threshold
    }
    // Asked for only at a level it hears.
    fn event(&self, level: Level, event: &S::Event) {
        let depth = self.depth + usize::from(self.shown);
        self.line(level, depth, Line::Event, event.to_string());
        self.core.send();
    }
    fn closed(&self, closed: Closed) {
        Node::closed(self, closed);
    }
}

struct Core<'k> {
    sink: Arc<dyn Sink + 'k>,
    threshold: Level,
    bars: bool,
    began: Instant,
    // On their way to the sink, in the order it gets them.
    queue: Relay<VecDeque<Record>>,
}

impl<'k> Core<'k> {
    fn new(sink: Arc<dyn Sink + 'k>, threshold: Level, bars: bool) -> Arc<Self> {
        Arc::new(Self {
            sink,
            threshold,
            bars: bars && threshold >= Level::Info,
            began: Instant::now(),
            queue: Relay::default(),
        })
    }

    fn write(&self, records: impl IntoIterator<Item = Record>) {
        self.queue.lock().state.extend(records);
    }

    // Gives the sink what is queued. Called with no lock held: the sink may wait on rayon, which may
    // run a task of the call on this thread.
    fn send(&self) {
        let record = |record| self.sink.record(record);
        self.queue.hand_over(|_| {}, VecDeque::pop_front, record);
    }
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
    // Its records and those of the scopes inside it, held until it closes; `None` where it writes
    // where its parent does.
    held: Option<Mutex<Vec<Record>>>,
    level: Level,
    shown: bool,
    // Of its own line; its children's lines sit one deeper if it is shown.
    depth: usize,
    thread: ThreadId,
    children: Mutex<Children>,
    // Its row, if it is shown and the log draws rows.
    bar: Option<u64>,
    // The row of the nearest shown scope above it.
    above: Option<u64>,
}

impl<'k> Node<'k> {
    // A scope opening on the current thread, the call's root without a parent.
    fn new<S: Reports + Display>(
        core: &Arc<Core<'k>>,
        parent: Option<&Arc<Node<'k>>>,
        scope: &S,
    ) -> Arc<Self> {
        let (name, level) = (scope.name(), scope.level());
        let shown = level <= core.threshold;
        // Worded first: a `Display` that panics leaves nothing claimed.
        let text = shown.then(|| scope.to_string());
        let thread = thread::current().id();
        // It writes where its parent does only on the parent's own thread, and only while no other
        // child does.
        let direct = parent.is_none_or(|parent| {
            thread == parent.thread && !std::mem::replace(&mut lock(&parent.children).direct, true)
        });
        let depth = parent.map_or(0, |parent| parent.depth + usize::from(parent.shown));
        // One numbering for the process: a sink that draws several calls, at once or through
        // several logs, never hears two rows under one id.
        static NEXT_BAR: AtomicUsize = AtomicUsize::new(0);
        let bar = (shown && core.bars).then(|| NEXT_BAR.fetch_add(1, Ordering::Relaxed) as u64);
        let above = parent.and_then(|parent| parent.bar.or(parent.above));
        let node = Arc::new(Self {
            core: Arc::clone(core),
            parent: parent.cloned(),
            held: (!direct).then(Mutex::default),
            level,
            shown,
            depth,
            thread,
            children: Mutex::new(Children::default()),
            bar,
            above,
        });
        if let Some(text) = text {
            node.line(level, depth, Line::Opened, text.clone());
            let sent = panic::catch_unwind(AssertUnwindSafe(|| core.send()));
            // Its row opens with it, whichever thread it is on: a held scope's lines wait, its row
            // does not.
            let row = Bar::Opened {
                parent: above,
                depth,
                text,
            };
            let drawn = panic::catch_unwind(AssertUnwindSafe(|| node.draw(row)));
            // Nothing else closes a scope whose opening panics, and its siblings would wait for it.
            if let Err(panic) = sent.and(drawn) {
                let closed = Closed {
                    name,
                    ended: Ended::Unwound,
                    elapsed: Duration::ZERO,
                };
                // Of several panics the first goes on, here and as a scope closes.
                let _ = panic::catch_unwind(AssertUnwindSafe(|| Node::closed(&node, closed)));
                panic::resume_unwind(panic);
            }
        }
        node
    }

    fn draw(&self, change: Bar) {
        if let Some(id) = self.bar {
            self.core.sink.bar(id, change);
        }
    }

    fn closed(&self, closed: Closed) {
        let drawn = panic::catch_unwind(AssertUnwindSafe(|| self.draw(Bar::Closed)));
        if self.shown {
            let line = Line::Closed {
                ended: closed.ended,
                elapsed: closed.elapsed,
            };
            // A closing names its scope; its opening said the rest.
            self.line(self.level, self.depth, line, closed.name.to_string());
        }
        if let Some(parent) = &self.parent {
            match &self.held {
                None => parent.direct_child_closed(),
                Some(held) => parent.adopt(std::mem::take(&mut *lock(held))),
            }
        }
        // Only now: a sink that panics leaves no sibling waiting for this scope.
        let sent = panic::catch_unwind(AssertUnwindSafe(|| self.core.send()));
        (drawn.and(sent)).unwrap_or_else(|panic| panic::resume_unwind(panic));
    }

    // The caller sends it.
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
        match (&self.held, &self.parent) {
            (Some(held), _) => lock(held).extend(records),
            (None, Some(parent)) => parent.write(records),
            (None, None) => self.core.write(records),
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
    }

    #[test]
    fn bytes_read_in_the_largest_unit_they_reach() {
        let read = |n| Bytes(n).to_string();
        assert_eq!(read(0), "0 B");
        assert_eq!(read(1023), "1023 B");
        assert_eq!(read(1024), "1.0 KiB");
        assert_eq!(read(675_532), "659.7 KiB");
        assert_eq!(read(3 << 30), "3.0 GiB");
        // Just under a unit, a count rounds into the next one.
        assert_eq!(read(1_048_550), "1.0 MiB");
        assert_eq!(read(1_048_524), "1023.9 KiB");
    }
}
