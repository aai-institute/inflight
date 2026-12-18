//! A log of a call: its scopes and events as lines a person reads top to bottom, the library's
//! own wording (`Display`) laid out by depth, with the time each scope took.
//!
//! Lines from the thread that opened the call's root are written as they happen. A scope opened
//! on another thread, or beside a sibling still open, is held and written whole when it closes,
//! under its own line; siblings appear in the order they closed and never interleave.

use std::collections::VecDeque;
use std::fmt::{self, Display};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use crate::observe::{lock, Closed, Ended, Listen, Opened, Progress, Reports};

/// How much of a log a line belongs to, from the fewest lines to the most; a threshold keeps
/// every line at or below it.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// A fact the caller should know but need not act on.
    Warn,
    /// The problem at the start, each phase opening and closing with its time, the summary.
    Info,
    /// The parts inside a phase.
    Debug,
    /// Per iteration.
    Trace,
}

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
    /// How many shown scopes it sits inside.
    pub depth: usize,
    /// What it is.
    pub line: Line,
    /// The library's wording: the scope's or the event's `Display`.
    pub text: String,
    /// Since the call began.
    pub at: Duration,
}

impl Display for Record {
    /// Indented two spaces a level; a closing says how it ended and its time.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:width$}", "", width = 2 * self.depth)?;
        match self.line {
            Line::Opened | Line::Event => f.write_str(&self.text),
            Line::Closed { ended, elapsed } => {
                let how = match ended {
                    Ended::Completed => "done",
                    Ended::Interrupted(_) => "interrupted",
                    Ended::Failed => "failed",
                    Ended::Unwound => "unwound",
                };
                write!(f, "{} {how} in {}", self.text, Seconds(elapsed))
            }
        }
    }
}

/// A duration as a person reads it: `1.23 s`, `45.6 ms`, `789 µs`.
#[derive(Clone, Copy, Debug)]
pub struct Seconds(pub Duration);

impl Display for Seconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.0.as_secs_f64();
        match s {
            s if s >= 1.0 => write!(f, "{s:.2} s"),
            s if s >= 1e-3 => write!(f, "{:.1} ms", s * 1e3),
            s => write!(f, "{:.0} µs", s * 1e6),
        }
    }
}

/// A bar's change, as a [`Sink`] hears it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bar {
    /// A scope at [`Level::Info`] or below stated a total: draw a bar for it.
    Opened {
        /// The scope's wording.
        text: String,
        /// Its total.
        total: u64,
    },
    /// The scope got this far.
    Moved {
        /// Units done.
        done: u64,
    },
    /// The scope ended.
    Closed,
}

/// Where a log's lines and bars go: a Python logger and its console, a `tracing` subscriber.
pub trait Sink: Sync {
    /// The most a call's log keeps, read once as the call starts; `None` keeps nothing.
    fn threshold(&self) -> Option<Level>;
    /// One line, in the order the log decided.
    fn record(&self, record: Record);
    /// Whether it draws bars; asked once as the call starts.
    fn draws_bars(&self) -> bool {
        false
    }
    /// A bar's change, from whichever thread reports it; `id` is the bar's within the call.
    fn bar(&self, _id: u64, _bar: Bar) {}
}

/// A call's log, a listener: each scope and event at or below the sink's threshold becomes a
/// [`Record`] for the sink. Pass it as the call's listener; its threshold is read when it is made.
pub struct Log<'k> {
    sink: &'k dyn Sink,
    threshold: Level,
    bars: bool,
    started: Instant,
    next_bar: AtomicU64,
    // Held while one record or a held scope's whole block goes to the sink.
    writing: Mutex<()>,
}

impl<'k> Log<'k> {
    /// A log into `sink`; `None` where the sink keeps nothing, so the caller passes no listener.
    pub fn new(sink: &'k dyn Sink) -> Option<Self> {
        sink.threshold().map(|threshold| Self {
            sink,
            threshold,
            bars: sink.draws_bars() && threshold >= Level::Info,
            started: Instant::now(),
            next_bar: AtomicU64::new(0),
            writing: Mutex::new(()),
        })
    }

    fn write(&self, records: impl IntoIterator<Item = Record>) {
        let _writing = lock(&self.writing);
        records.into_iter().for_each(|r| self.sink.record(r));
    }

    fn record(&self, level: Level, depth: usize, line: Line, text: String) -> Record {
        Record {
            level,
            depth,
            line,
            text,
            at: self.started.elapsed(),
        }
    }
}

impl fmt::Debug for Log<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Log")
            .field("threshold", &self.threshold)
            .finish_non_exhaustive()
    }
}

impl<S> Listen<S> for Log<'_>
where
    S: Reports + Display,
    S::Event: Display,
{
    fn open(&self, root: &S) -> Opened<'_, S> {
        Opened::With(Box::new(Node::root(self, root)))
    }
}

// Where a scope's records go.
enum Out<'n> {
    // Straight to the sink.
    Live,
    // Held until the scope closes, then handed to its parent.
    Held(Mutex<Vec<Record>>),
    // The parent's: a scope inside a held one, on the held one's thread, writes into its holding.
    Parents(&'n Out<'n>),
}

// A live child open now: another child opened meanwhile is held, and its records wait behind it.
#[derive(Default)]
struct Children {
    live: bool,
    waiting: VecDeque<Vec<Record>>,
}

// One scope as the log hears it.
struct Node<'l, 'n> {
    log: &'l Log<'l>,
    parent: Option<&'n Node<'l, 'n>>,
    out: Out<'n>,
    level: Level,
    shown: bool,
    // Of its own line; its children's lines sit one deeper if it is shown.
    depth: usize,
    text: String,
    thread: ThreadId,
    children: Mutex<Children>,
    // Its bar, once it states a total.
    bar: OnceLock<Option<u64>>,
    // Whether it reported progress of its own, which its bar then shows alone.
    own: AtomicBool,
    // The most its bar has shown: a bar never moves back.
    shown_done: AtomicU64,
}

impl<'l, 'n> Node<'l, 'n> {
    fn root<S: Reports + Display>(log: &'l Log<'l>, scope: &S) -> Self {
        let node = Self::new(log, None, Out::Live, scope, 0);
        node.opened();
        node
    }

    fn new<S: Reports + Display>(
        log: &'l Log<'l>,
        parent: Option<&'n Node<'l, 'n>>,
        out: Out<'n>,
        scope: &S,
        depth: usize,
    ) -> Self {
        let level = scope.level();
        let shown = level <= log.threshold;
        Self {
            log,
            parent,
            out,
            level,
            shown,
            depth,
            // Only a shown scope's wording is ever written.
            text: if shown {
                scope.to_string()
            } else {
                String::new()
            },
            thread: thread::current().id(),
            children: Mutex::new(Children::default()),
            bar: OnceLock::new(),
            own: AtomicBool::new(false),
            shown_done: AtomicU64::new(0),
        }
    }

    fn draws_bar(&self) -> bool {
        self.log.bars && self.shown && self.level <= Level::Info
    }

    // A hidden scope's progress: drawn at the nearest scope that draws bars, unless a scope on the
    // way, or that one, counts its own work (a single solve's bar shows its LSMR's residual, a
    // batch's its columns; setup's its domains, not each domain's factorization).
    fn rolled_up(&self, progress: Progress) {
        if self.own.load(Ordering::Relaxed) {
            return;
        }
        match (self.draws_bar(), self.parent) {
            (true, _) => self.draw(progress),
            (false, Some(parent)) => parent.rolled_up(progress),
            (false, None) => {}
        }
    }

    fn draw(&self, progress: Progress) {
        let Some(total) = progress.total else { return };
        let id = *self.bar.get_or_init(|| {
            let id = self.log.next_bar.fetch_add(1, Ordering::Relaxed);
            let text = self.text.clone();
            self.log.sink.bar(id, Bar::Opened { text, total });
            Some(id)
        });
        let before = self.shown_done.fetch_max(progress.done, Ordering::Relaxed);
        if let (Some(id), true) = (id, progress.done > before) {
            self.log.sink.bar(
                id,
                Bar::Moved {
                    done: progress.done,
                },
            );
        }
    }

    fn inner_depth(&self) -> usize {
        self.depth + usize::from(self.shown)
    }

    fn opened(&self) {
        if self.shown {
            let record = self
                .log
                .record(self.level, self.depth, Line::Opened, self.text.clone());
            self.write(record);
        }
    }

    // A record of this scope's, as its out says.
    fn write(&self, record: Record) {
        push(&self.out, self.log, vec![record]);
    }

    // A held child's records, whole: to the sink if this scope is live and no live child is open,
    // else after the live child closes, or into this scope's own holding.
    fn adopt(&self, records: Vec<Record>) {
        if let Out::Live = self.out {
            let mut children = lock(&self.children);
            if children.live {
                children.waiting.push_back(records);
                return;
            }
        }
        push(&self.out, self.log, records);
    }

    // A live child closed: write what waited behind it.
    fn live_child_closed(&self) {
        let waiting = {
            let mut children = lock(&self.children);
            children.live = false;
            std::mem::take(&mut children.waiting)
        };
        waiting.into_iter().for_each(|records| self.adopt(records));
    }
}

fn push(out: &Out<'_>, log: &Log<'_>, records: Vec<Record>) {
    match out {
        Out::Live => log.write(records),
        Out::Held(held) => lock(held).extend(records),
        Out::Parents(out) => push(out, log, records),
    }
}

impl<'l, 'n, S> Listen<S> for Node<'l, 'n>
where
    S: Reports + Display,
    S::Event: Display,
{
    fn open(&self, scope: &S) -> Opened<'_, S> {
        let same_thread = thread::current().id() == self.thread;
        let out = match &self.out {
            // Live only on this scope's own thread, and only while no other child is live.
            Out::Live
                if same_thread && !std::mem::replace(&mut lock(&self.children).live, true) =>
            {
                Out::Live
            }
            Out::Held(_) | Out::Parents(_) if same_thread => Out::Parents(&self.out),
            _ => Out::Held(Mutex::new(Vec::new())),
        };
        let child = Node::new(self.log, Some(self), out, scope, self.inner_depth());
        child.opened();
        Opened::With(Box::new(child))
    }

    fn progress(&self, progress: Progress) {
        if !self.log.bars {
            return;
        }
        self.own.store(true, Ordering::Relaxed);
        match (self.draws_bar(), self.parent) {
            (true, _) => self.draw(progress),
            (false, Some(parent)) => parent.rolled_up(progress),
            (false, None) => {}
        }
    }

    fn hears(&self, level: Level) -> bool {
        level <= self.log.threshold
    }

    fn event_at(&self, level: Level, event: &S::Event) {
        if level <= self.log.threshold {
            let record = self
                .log
                .record(level, self.inner_depth(), Line::Event, event.to_string());
            self.write(record);
        }
    }

    fn closed(&self, closed: Closed) {
        if let Some(Some(id)) = self.bar.get() {
            self.log.sink.bar(*id, Bar::Closed);
        }
        if self.shown {
            let line = Line::Closed {
                ended: closed.ended,
                elapsed: closed.elapsed,
            };
            // A closing names its scope; its opening said the rest.
            let record = self
                .log
                .record(self.level, self.depth, line, closed.name.to_string());
            self.write(record);
        }
        let Some(parent) = self.parent else { return };
        match &self.out {
            Out::Live => parent.live_child_closed(),
            Out::Held(held) => parent.adopt(std::mem::take(&mut *lock(held))),
            Out::Parents(_) => {}
        }
    }
}

/// A [`Sink`] into `tracing`, made by [`tracing_sink!`](crate::tracing_sink) in the library whose
/// target filters it: each record an event at its level, its text indented by depth.
#[cfg(feature = "tracing")]
pub struct Tracing<W> {
    threshold: Option<Level>,
    write: W,
}

#[cfg(feature = "tracing")]
impl<W: Fn(&Record) + Sync> Tracing<W> {
    /// The most `enabled` says the subscriber keeps, read now; `write` emits a record.
    pub fn new(enabled: impl Fn(Level) -> bool, write: W) -> Self {
        let threshold = [Level::Trace, Level::Debug, Level::Info, Level::Warn]
            .into_iter()
            .find(|&level| enabled(level));
        Self { threshold, write }
    }
}

#[cfg(feature = "tracing")]
impl<W: Fn(&Record) + Sync> Sink for Tracing<W> {
    fn threshold(&self) -> Option<Level> {
        self.threshold
    }
    fn record(&self, record: Record) {
        (self.write)(&record);
    }
}

#[cfg(feature = "tracing")]
#[doc(hidden)]
pub use tracing as __tracing;

/// A [`Tracing`] sink under `target`, the library's crate name, so a subscriber's filter
/// (`RUST_LOG=within=debug`) sets its threshold.
#[cfg(feature = "tracing")]
#[macro_export]
macro_rules! tracing_sink {
    ($target:literal) => {
        $crate::log::Tracing::new(
            |level| {
                use $crate::log::__tracing as t;
                match level {
                    $crate::Level::Warn => t::enabled!(target: $target, t::Level::WARN),
                    $crate::Level::Info => t::enabled!(target: $target, t::Level::INFO),
                    $crate::Level::Debug => t::enabled!(target: $target, t::Level::DEBUG),
                    _ => t::enabled!(target: $target, t::Level::TRACE),
                }
            },
            |record: &$crate::log::Record| {
                use $crate::log::__tracing as t;
                match record.level {
                    $crate::Level::Warn => t::event!(target: $target, t::Level::WARN, "{record}"),
                    $crate::Level::Info => t::event!(target: $target, t::Level::INFO, "{record}"),
                    $crate::Level::Debug => t::event!(target: $target, t::Level::DEBUG, "{record}"),
                    _ => t::event!(target: $target, t::Level::TRACE, "{record}"),
                }
            },
        )
    };
}
