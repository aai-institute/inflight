//! A log of a call: its scopes and events as lines a person reads top to bottom, the library's
//! own wording (`Display`) laid out by depth, with the time each scope took, and bars for the
//! scopes at [`Level::Info`] that count their work or converge.
//!
//! Lines from the thread that opened the call's root are written as they happen. A scope opened
//! on another thread, or beside a sibling still open, is held and written whole when it closes,
//! under its own line; siblings appear in the order they closed and never interleave.
//!
//! A bar shows its scope's reading by the rule [`Tally::new`](crate::Tally::new) counts by: its
//! own count once it reports one, else the convergence reported in it or rising from an open part,
//! else its parts' counts summed; a part is a child at a finer level.

use std::fmt::{self, Display};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use crate::count::{Gauge, Gauged, Reading};
use crate::observe::{lock, Closed, Convergence, Ended, Level, Listen, Opened, Progress, Reports};

#[cfg(feature = "tracing")]
mod spans;
#[cfg(feature = "tracing")]
pub use spans::Spans;

#[cfg(feature = "console")]
mod console;
#[cfg(feature = "console")]
pub use console::{console, Console};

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
    /// The library's wording: the scope's or the event's `Display`; a closing's is the scope's
    /// name.
    pub text: String,
}

impl Display for Record {
    /// Indented two spaces a level; a closing says how it ended and its time.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
        while size >= 1024.0 && unit + 1 < UNITS.len() {
            (size, unit) = (size / 1024.0, unit + 1);
        }
        write!(f, "{size:.1} {}", UNITS[unit])
    }
}

/// A bar's change, as a [`Sink`] hears it: first [`Opened`](Bar::Opened), then any number of
/// readings, then [`Closed`](Bar::Closed).
#[derive(Clone, Debug, PartialEq)]
pub enum Bar {
    /// A scope at [`Level::Info`] has a reading: draw a bar for it.
    Opened {
        /// The scope's name, which labels the bar.
        name: &'static str,
        /// The scope's wording, which the log's line above the bar says.
        text: String,
        /// Since the scope opened, where the bar's clock starts.
        elapsed: Duration,
    },
    /// The scope's count: a share of a total, with the time left.
    Count {
        /// Units done.
        done: u64,
        /// Units in all, when known.
        total: Option<u64>,
    },
    /// The scope's convergence: no time left, and it may go back.
    Converging {
        /// The latest error estimate.
        estimate: f64,
        /// The error it stops at.
        tol: f64,
        /// The estimate's way from the bar's first estimate down to `tol`, on a log scale, in
        /// `[0, 1]`.
        share: f64,
    },
    /// The scope ended.
    Closed,
}

/// Where a log's lines and bars go: a Python logger and its console, a terminal.
pub trait Sink: Send + Sync {
    /// One line, in the order the log decided.
    fn record(&self, record: Record);
    /// A bar's change, from whichever thread reports it; `id` is the bar's alone, among
    /// every bar of the process.
    fn bar(&self, _id: u64, _bar: Bar) {}
}

/// A call's log, a listener: each scope and event at or above `threshold` becomes a [`Record`]
/// for the sink, and, with `bars`, each scope at [`Level::Info`] or above with a reading a bar.
/// One log hears one call.
pub struct Log<'k>(Arc<Core<'k>>);

impl<'k> Log<'k> {
    /// A log into `sink`, keeping lines at or above `threshold`; bars only at `Info` and below.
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
        let node = Node::root(&self.0, root.level(), root.name(), || root.to_string());
        let counts = node.draws();
        Opened::With(Box::new(Heard {
            node,
            gauge: Gauge::default(),
            parent: None,
            counts,
        }))
    }
}

// One scope as a `Log` hears it: its node in the layout, and its reading by the counting rule.
struct Heard<'p, 'k> {
    node: Arc<Node<'k>>,
    gauge: Gauge,
    parent: Option<&'p Heard<'p, 'k>>,
    counts: bool,
}

impl Gauged for Heard<'_, '_> {
    fn gauge(&self) -> &Gauge {
        &self.gauge
    }
    fn level(&self) -> Level {
        self.node.level
    }
    fn parent(&self) -> Option<&Self> {
        self.parent
    }
    fn show(&self, now: Reading) {
        self.node.draw(now);
    }
    fn counts(&self) -> bool {
        self.counts
    }
}

impl<S> Listen<S> for Heard<'_, '_>
where
    S: Reports + Display,
    S::Event: Display,
{
    fn open(&self, scope: &S) -> Opened<'_, S> {
        let node = self
            .node
            .child(scope.level(), scope.name(), || scope.to_string());
        let counts = self.counts_child(node.level, node.draws());
        Opened::With(Box::new(Heard {
            node,
            gauge: Gauge::default(),
            parent: Some(self),
            counts,
        }))
    }
    fn progress(&self, progress: Progress) {
        Gauged::own(self, progress);
    }
    fn converge(&self, convergence: Convergence) {
        Gauged::converge(self, convergence);
    }
    fn hears(&self, level: Level) -> bool {
        level <= self.node.core.threshold
    }
    fn event(&self, level: Level, event: &S::Event) {
        self.node.event(level, || event.to_string());
    }
    fn closed(&self, closed: Closed) {
        Gauged::ended(self, closed.ended);
        self.node.closed(closed);
    }
}

// What one call's log shares across its scopes.
pub(crate) struct Core<'k> {
    sink: Arc<dyn Sink + 'k>,
    threshold: Level,
    bars: bool,
    // Held while one record or a held scope's whole block goes to the sink.
    writing: Mutex<()>,
}

impl<'k> Core<'k> {
    pub(crate) fn new(sink: Arc<dyn Sink + 'k>, threshold: Level, bars: bool) -> Arc<Self> {
        Arc::new(Self {
            sink,
            threshold,
            bars: bars && threshold >= Level::Info,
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

// One scope in a log's layout: where its lines go, and its bar.
pub(crate) struct Node<'k> {
    core: Arc<Core<'k>>,
    parent: Option<Arc<Node<'k>>>,
    out: Out<'k>,
    pub(crate) level: Level,
    shown: bool,
    // Of its own line; its children's lines sit one deeper if it is shown.
    depth: usize,
    name: &'static str,
    text: String,
    thread: ThreadId,
    children: Mutex<Children>,
    bar: OnceLock<u64>,
    // A convergence bar's first estimate, where its share starts.
    first: OnceLock<f64>,
    start: Instant,
}

impl<'k> Node<'k> {
    pub(crate) fn root(
        core: &Arc<Core<'k>>,
        level: Level,
        name: &'static str,
        text: impl FnOnce() -> String,
    ) -> Arc<Self> {
        let node = Arc::new(Self::new(core, None, Out::Live, level, name, text, 0));
        node.opened();
        node
    }

    fn new(
        core: &Arc<Core<'k>>,
        parent: Option<Arc<Node<'k>>>,
        out: Out<'k>,
        level: Level,
        name: &'static str,
        text: impl FnOnce() -> String,
        depth: usize,
    ) -> Self {
        let shown = level <= core.threshold;
        Self {
            core: Arc::clone(core),
            parent,
            out,
            level,
            shown,
            depth,
            name,
            // Only a shown scope's wording is ever written.
            text: if shown { text() } else { String::new() },
            thread: thread::current().id(),
            children: Mutex::new(Children::default()),
            bar: OnceLock::new(),
            first: OnceLock::new(),
            start: Instant::now(),
        }
    }

    // A scope opening inside this one, on the current thread.
    pub(crate) fn child(
        self: &Arc<Self>,
        level: Level,
        name: &'static str,
        text: impl FnOnce() -> String,
    ) -> Arc<Self> {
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
            name,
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
    }

    pub(crate) fn event(&self, level: Level, text: impl FnOnce() -> String) {
        if level <= self.core.threshold {
            let depth = self.depth + usize::from(self.shown);
            self.line(level, depth, Line::Event, text());
        }
    }

    // Whether it draws a bar once it has a reading.
    pub(crate) fn draws(&self) -> bool {
        self.core.bars && self.shown && self.level <= Level::Info
    }

    // The scope's reading, drawn as its bar if it draws one.
    pub(crate) fn draw(&self, reading: Reading) {
        if !self.draws() {
            return;
        }
        let bar = match reading {
            Reading::Nothing => return,
            Reading::Count(Progress { done, total }) => Bar::Count { done, total },
            Reading::Converging(Convergence { estimate, tol }) if estimate.is_finite() => {
                let first = *self.first.get_or_init(|| estimate);
                Bar::Converging {
                    estimate,
                    tol,
                    share: share(first, estimate, tol),
                }
            }
            Reading::Converging(_) => return,
        };
        let id = *self.bar.get_or_init(|| {
            // One numbering for the process: a sink that draws several calls, at once or through
            // several logs, never hears two bars under one id.
            static NEXT_BAR: AtomicU64 = AtomicU64::new(0);
            let id = NEXT_BAR.fetch_add(1, Ordering::Relaxed);
            let (name, text, elapsed) = (self.name, self.text.clone(), self.start.elapsed());
            let opened = Bar::Opened {
                name,
                text,
                elapsed,
            };
            self.core.sink.bar(id, opened);
            id
        });
        self.core.sink.bar(id, bar);
    }

    pub(crate) fn closed(&self, closed: Closed) {
        if let Some(&id) = self.bar.get() {
            self.core.sink.bar(id, Bar::Closed);
        }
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

    // One line of this scope's own.
    fn line(&self, level: Level, depth: usize, line: Line, text: String) {
        self.write(vec![Record {
            level,
            depth,
            line,
            text,
        }]);
    }

    // Records of this scope's own, as its out says.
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

/// The steps a bar is drawn in: a convergence's share, and how finely a reading moves a span.
#[cfg(feature = "tracing")]
pub(crate) const STEPS: u64 = 1000;

// What a sink that draws bars shares: when a bar draws, in which shape, and what it holds.
#[cfg(feature = "console")]
pub(crate) mod drawing {
    use std::collections::HashMap;
    use std::fmt;
    use std::time::{Duration, Instant};

    use super::Bar;

    /// How long a bar waits before it draws, so a short call draws nothing.
    pub(crate) const DELAY: Duration = Duration::from_millis(500);

    /// Which of a sink's formats a bar draws with.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Shape {
        /// A share of a known total, with the time left.
        Count,
        /// A count whose total is unknown.
        OpenCount,
        /// An estimate's way to its tolerance, no time left.
        Converging,
    }

    /// A convergence bar's label: `estimate 3.1e-5, tol 1e-8`.
    pub(crate) struct Label {
        pub(crate) estimate: f64,
        pub(crate) tol: f64,
    }

    impl fmt::Display for Label {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "estimate {:.1e}, tol {:.0e}", self.estimate, self.tol)
        }
    }

    /// A bar a sink knows of: its scope's name, which labels it, since when the scope is open,
    /// and, once drawn, the sink's bar `B` and the shape it draws.
    pub(crate) struct Drawn<B> {
        pub(crate) name: &'static str,
        pub(crate) opened: Instant,
        pub(crate) bar: Option<(B, Shape)>,
        // The latest reading that came before the delay, until it is drawn.
        waiting: Option<Bar>,
    }

    /// What a bar's change asks of the sink.
    pub(crate) enum Step<'d, B> {
        /// Nothing yet.
        Wait,
        /// Close this bar.
        Close(B),
        /// Draw the reading on `drawn`'s bar, made anew in `shape` where it has none; `old`, of
        /// another shape, closed first.
        Draw {
            drawn: &'d mut Drawn<B>,
            shape: Shape,
            old: Option<B>,
        },
    }

    /// A sink's bars, by id.
    pub(crate) struct Bars<B>(HashMap<u64, Drawn<B>>);

    impl<B> Default for Bars<B> {
        fn default() -> Self {
            Self(HashMap::new())
        }
    }

    impl<B> Bars<B> {
        /// The readings that came before their bars' [`DELAY`], once it has passed, in the bars'
        /// order: each is a change for the sink to draw now, since its scope may report nothing
        /// more for long.
        pub(crate) fn due(&mut self) -> Vec<(u64, Bar)> {
            let mut due: Vec<_> = self
                .0
                .iter_mut()
                .filter(|(_, drawn)| drawn.opened.elapsed() >= DELAY)
                .filter_map(|(&id, drawn)| Some((id, drawn.waiting.take()?)))
                .collect();
            due.sort_by_key(|&(id, _)| id);
            due
        }

        /// Bar `id`'s change: an opening is kept, a closing hands its bar back, and a reading
        /// draws once its scope has been open for [`DELAY`]; one that comes sooner is kept, and
        /// is [`due`](Self::due) then.
        pub(crate) fn change(&mut self, id: u64, change: &Bar) -> Step<'_, B> {
            let shape = match change {
                Bar::Opened { name, elapsed, .. } => {
                    let opened = Instant::now()
                        .checked_sub(*elapsed)
                        .unwrap_or_else(Instant::now);
                    let (name, bar, waiting) = (*name, None, None);
                    let drawn = Drawn {
                        name,
                        opened,
                        bar,
                        waiting,
                    };
                    self.0.insert(id, drawn);
                    return Step::Wait;
                }
                Bar::Closed => {
                    return match self.0.remove(&id).and_then(|drawn| drawn.bar) {
                        Some((bar, _)) => Step::Close(bar),
                        None => Step::Wait,
                    };
                }
                Bar::Count { total: Some(_), .. } => Shape::Count,
                Bar::Count { total: None, .. } => Shape::OpenCount,
                Bar::Converging { .. } => Shape::Converging,
            };
            match self.0.get_mut(&id) {
                Some(drawn) if drawn.opened.elapsed() >= DELAY => {
                    drawn.waiting = None;
                    // A bar whose shape changed is drawn anew.
                    let old = drawn
                        .bar
                        .take_if(|(_, was)| *was != shape)
                        .map(|(old, _)| old);
                    Step::Draw { drawn, shape, old }
                }
                Some(drawn) => {
                    drawn.waiting = Some(change.clone());
                    Step::Wait
                }
                None => Step::Wait,
            }
        }
    }
}

// The estimate's way from `first` down to `tol`, on a log scale, in `[0, 1]`.
pub(crate) fn share(first: f64, estimate: f64, tol: f64) -> f64 {
    if estimate <= tol {
        return 1.0;
    }
    // The first estimate met the tolerance: there is no way down to measure a later one on.
    if first <= tol {
        return 0.0;
    }
    let share = (first / estimate).ln() / (first / tol).ln();
    if share.is_finite() {
        share.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::{share, Bytes, Seconds};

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

    #[cfg(feature = "console")]
    #[test]
    fn a_reading_that_came_before_the_delay_is_due_once_the_delay_has_passed() {
        use super::drawing::{Bars, Step, DELAY};
        use super::Bar;

        let mut bars = Bars::<()>::default();
        let opened = Bar::Opened {
            name: "phase",
            text: "phase: 3 parts".into(),
            elapsed: std::time::Duration::ZERO,
        };
        let stated = Bar::Count {
            done: 0,
            total: Some(3),
        };
        assert!(matches!(bars.change(0, &opened), Step::Wait));
        assert!(matches!(bars.change(0, &stated), Step::Wait));
        assert_eq!(bars.due(), []);
        std::thread::sleep(DELAY);
        // Its scope reports nothing more for a long while: the bar draws what it stated.
        assert_eq!(bars.due(), [(0, stated.clone())]);
        assert!(matches!(bars.change(0, &stated), Step::Draw { .. }));
        assert_eq!(bars.due(), []);
    }

    #[test]
    fn an_estimate_back_above_a_tolerance_the_first_one_met_is_not_shown_as_met() {
        assert_eq!(share(1e-9, 1e-9, 1e-8), 1.0);
        assert_eq!(share(1e-9, 1e-3, 1e-8), 0.0);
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
    fn a_convergence_share_is_the_log_scale_way_to_tol() {
        assert_eq!(share(1.0, 1.0, 1e-8), 0.0);
        assert!((share(1.0, 1e-4, 1e-8) - 0.5).abs() < 1e-12);
        assert_eq!(share(1.0, 1e-9, 1e-8), 1.0);
        // An estimate above the first goes back to nothing, not below it.
        assert_eq!(share(1e-2, 1.0, 1e-8), 0.0);
    }
}
