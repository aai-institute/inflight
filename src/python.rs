use std::collections::HashMap;
use std::fmt::Display;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use pyo3::exceptions::{
    PyInterruptedError, PyKeyboardInterrupt, PyModuleNotFoundError, PyTimeoutError, PyValueError,
};
use pyo3::types::{PyAnyMethods, PyDict, PyDictMethods};
use pyo3::{Py, PyAny, PyErr, PyResult, Python};

use crate::log::{Bar, Line, Log, Record, Seconds, Sink};
use crate::observe::lock;
use crate::{
    Control, Convergence, Deadline, Flag, Interrupt, Interruption, Level, Listen, Progress, Reports,
};

/// How long a signal may wait for the main thread to notice it.
const SIGNAL_POLL: Duration = Duration::from_millis(50);

/// Runs `work` beside the main thread with the GIL released; an exception from a signal handler interrupts it.
///
/// # Errors
/// The signal handler's exception, else `work`'s error.
///
/// # Panics
/// Resumes `work`'s panic.
pub fn interruptible<T: Send>(
    py: Python<'_>,
    work: impl FnOnce(&Flag) -> PyResult<T> + Send,
) -> PyResult<T> {
    interruptible_with(py, |_| Ok(()), work)
}

/// As [`interruptible`], and runs `on_wake` on the main thread after each signal check and once after `work` ends; its error interrupts `work` too.
///
/// # Errors
/// The signal handler's or `on_wake`'s exception, else `work`'s error.
///
/// # Panics
/// Resumes `work`'s panic; a panic in `on_wake` interrupts `work` and resumes once it ends.
pub fn interruptible_with<T: Send>(
    py: Python<'_>,
    mut on_wake: impl FnMut(Python<'_>) -> PyResult<()>,
    work: impl FnOnce(&Flag) -> PyResult<T> + Send,
) -> PyResult<T> {
    let (flag, done, main) = (Flag::new(), AtomicBool::new(false), thread::current());
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            // Dropped as `work` returns or unwinds, so a panic still wakes the main thread to resume it.
            let _done = Done(&done, main);
            work(&flag)
        });
        // Dropped before the scope waits on `work`, so a panic here still interrupts it; once `work` ended, no one sees it.
        let _interrupt = Interrupting(&flag);
        let mut raised = Ok(());
        loop {
            // Read before waking, so the last wake sees everything `work` reported.
            let finished = done.load(Ordering::Acquire);
            if raised.is_ok() {
                raised = match py.check_signals() {
                    Err(signal) => {
                        flag.raise(Interruption::Signal);
                        Err(signal)
                    }
                    Ok(()) => on_wake(py).inspect_err(|_| flag.raise(Interruption::Requested)),
                };
            }
            if finished {
                break;
            }
            py.detach(|| thread::park_timeout(SIGNAL_POLL));
        }
        let result = worker
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        raised.and(result)
    })
}

// Marks the work done and wakes the main thread when dropped.
struct Done<'a>(&'a AtomicBool, thread::Thread);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        self.1.unpark();
    }
}

// Interrupts the work when dropped.
struct Interrupting<'a>(&'a Flag);

impl Drop for Interrupting<'_> {
    fn drop(&mut self) {
        self.0.raise(Interruption::Requested);
    }
}

impl From<Interruption> for PyErr {
    fn from(reason: Interruption) -> Self {
        match reason {
            Interruption::Signal => PyKeyboardInterrupt::new_err("interrupted by a signal"),
            Interruption::Deadline => PyTimeoutError::new_err("interrupted at its deadline"),
            Interruption::Requested => PyInterruptedError::new_err("interrupted on request"),
            Interruption::Rule(rule) => {
                PyInterruptedError::new_err(format!("interrupted by its {rule}"))
            }
        }
    }
}

/// The limit a Python caller set on one call, as `timeout` seconds; interrupts any algorithm.
#[derive(Debug)]
pub struct Limits(Deadline);

impl Limits {
    /// A deadline `timeout` seconds from now; none without a timeout.
    ///
    /// # Errors
    /// `ValueError` for a timeout that is negative or not finite.
    pub fn new(timeout: Option<f64>) -> PyResult<Self> {
        let deadline = timeout
            .map(|seconds| {
                Duration::try_from_secs_f64(seconds)
                    .map(Deadline::after)
                    .map_err(|_| {
                        PyValueError::new_err(
                            "timeout must be a finite, nonnegative number of seconds",
                        )
                    })
            })
            .transpose()?;
        Ok(Self(deadline.unwrap_or(Deadline::NEVER)))
    }
}

impl Interrupt for Limits {
    fn check(&self) -> ControlFlow<Interruption> {
        self.0.check()
    }
}

/// Python's level for trace, below `DEBUG`.
const TRACE: u32 = 5;

/// Python's level for `level`: `WARNING`, `INFO`, `DEBUG`, and [`TRACE`].
const fn python_level(level: Level) -> u32 {
    match level {
        Level::Warn => 30,
        Level::Info => 20,
        Level::Debug => 10,
        Level::Trace => TRACE,
    }
}

/// Names Python's level 5 `TRACE`, so a trace line says `TRACE` where a handler prints its level
/// and `setLevel("TRACE")` works; a name the application gave the level stays. For a library's
/// module to call as it is imported.
///
/// # Errors
/// Python's, importing `logging` or naming the level.
pub fn name_trace_level(py: Python<'_>) -> PyResult<()> {
    let logging = py.import("logging")?;
    let named: String = logging.call_method1("getLevelName", (TRACE,))?.extract()?;
    if named == format!("Level {TRACE}") {
        logging.call_method1("addLevelName", (TRACE, "TRACE"))?;
    }
    Ok(())
}

// A call's log into a Python logger, and its rows on the console: what whichever thread reports
// is pending until `drain` hands it to `logging` and to `tqdm` on the thread that holds the GIL.
struct Console {
    logger: Py<PyAny>,
    // Whether rows are drawn: on a terminal or in a notebook. Elsewhere they are written as lines,
    // now and then.
    interactive: bool,
    // `tqdm.auto.tqdm`, imported at the first row drawn; `None` without tqdm.
    tqdm: OnceLock<Option<Py<PyAny>>>,
    pending: Pending,
    rows: Mutex<Rows<Py<PyAny>>>,
}

impl Console {
    // Into the logger `name`, with the finest level it is enabled for, if any, and whether it
    // keeps rows: at `INFO` and finer.
    fn new(py: Python<'_>, name: &str) -> PyResult<(Self, Option<Level>, bool)> {
        let logger = py.import("logging")?.call_method1("getLogger", (name,))?;
        // As `logging` decides, `disabled` loggers and `logging.disable` included.
        let mut threshold = None;
        for level in [Level::Trace, Level::Debug, Level::Info, Level::Warn] {
            if logger
                .call_method1("isEnabledFor", (python_level(level),))?
                .extract()?
            {
                threshold = Some(level);
                break;
            }
        }
        let rows = threshold >= Some(Level::Info);
        let console = Self {
            logger: logger.unbind(),
            interactive: rows && interactive(py)?,
            tqdm: OnceLock::new(),
            pending: Pending::default(),
            rows: Mutex::default(),
        };
        Ok((console, threshold, rows))
    }

    // Hands what is pending to `logging` and `tqdm`, in order, then draws the rows, or writes
    // them where nothing draws. Where a handler raises on a line, or tqdm on a row, the rest is
    // still handed over, and the first exception is the error.
    fn drain(&self, py: Python<'_>) -> PyResult<()> {
        // One drain at a time: a handler that drains again, or another thread's drain while a
        // handler of this one has released the GIL, finds this one at work and leaves it the rest.
        let mut rows = match self.rows.try_lock() {
            Ok(rows) => rows,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return Ok(()),
        };
        let mut raised = None;
        let mut keep = |done: PyResult<()>| {
            if let Err(error) = done {
                raised.get_or_insert(error);
            }
        };
        let (queue, readings) = self.pending.take();
        let mut lines = Vec::new();
        for queued in queue {
            match queued {
                Queued::Line(record) => lines.push(record),
                Queued::Opened(id, opening) => rows.open(id, opening),
                Queued::Closed(id) => {
                    // The lines before its closing are written with its row still there.
                    if let Some(bar) = rows.close(id) {
                        keep(self.write(py, std::mem::take(&mut lines), true));
                        keep(bar.bind(py).call_method0("close").map(drop));
                    }
                }
            }
        }
        for (id, reading) in readings {
            rows.read(id, reading);
        }
        keep(self.write(py, lines, rows.any_drawn()));
        if self.interactive {
            keep(self.draw(py, &mut rows));
        }
        // Where nothing draws them: no terminal, or no tqdm to draw with.
        if !self.interactive || matches!(self.tqdm.get(), Some(None)) {
            let said = rows.said();
            keep(self.write(py, said, false));
        }
        raised.map_or(Ok(()), Err)
    }

    // Lines to the application's handlers; while rows are drawn, with the rows cleared and
    // redrawn after, so the lines stay above the rows and no handler is replaced.
    fn write(&self, py: Python<'_>, lines: Vec<Record>, drawn: bool) -> PyResult<()> {
        if lines.is_empty() {
            return Ok(());
        }
        let logger = self.logger.bind(py);
        // Every line, also after one a handler raised on.
        let write = || {
            let logged = lines.into_iter().map(|record| {
                let level = python_level(record.level);
                logger.call_method1("log", (level, record.to_string()))
            });
            let raised = logged.filter_map(Result::err).reduce(|first, _| first);
            raised.map_or(Ok(()), Err)
        };
        match (self.tqdm.get(), drawn) {
            (Some(Some(tqdm)), true) => {
                let mode = tqdm.bind(py).call_method0("external_write_mode")?;
                mode.call_method0("__enter__")?;
                let written = write();
                let none = py.None();
                mode.call_method1("__exit__", (&none, &none, &none))?;
                written
            }
            _ => write(),
        }
    }

    // The rows open past their delay, each on the line the tree gives it: a row is made where it
    // has none, moved where the rows above it changed, and drawn again where its reading changed
    // or its clock moved.
    fn draw(&self, py: Python<'_>, rows: &mut Rows<Py<PyAny>>) -> PyResult<()> {
        let due = rows.due();
        // Every row that moves is cleared where it stood before any is drawn where it goes.
        for (position, id) in due.iter().enumerate() {
            let row = rows.rows.get_mut(id).expect("a due row is a row");
            let shape = row.reading.shape();
            // A row whose shape changed is made anew.
            if let Some(old) = row.drawn.take_if(|drawn| drawn.shape != shape) {
                old.bar.bind(py).call_method0("close")?;
            }
            if let Some(drawn) = row.drawn.as_mut().filter(|d| d.position != position) {
                let bar = drawn.bar.bind(py);
                bar.call_method0("clear")?;
                // tqdm keeps a position it was given as its negative.
                bar.setattr("pos", -(position as i64))?;
                drawn.position = position;
                row.changed = true;
                drawn.at = None;
            }
        }
        for (position, id) in due.iter().enumerate() {
            let row = rows.rows.get_mut(id).expect("a due row is a row");
            let bar = match &mut row.drawn {
                Some(drawn) => {
                    let since = drawn.at.map(|at| at.elapsed());
                    let paced = since.is_none_or(|since| since >= PACE);
                    // Its clock reads whole seconds since its scope opened: drawn as each passes,
                    // so every row's clock moves with the others'.
                    let second = row.opened.elapsed().as_secs();
                    if !(row.changed && paced || second != drawn.second) {
                        continue;
                    }
                    drawn.at = Some(Instant::now());
                    drawn.second = second;
                    let bar = drawn.bar.bind(py).clone();
                    // Its format only where its reading changed: its clock tqdm keeps.
                    if row.changed {
                        let (format, total) = row.reading.drawn();
                        bar.setattr("total", total)?;
                        bar.setattr("bar_format", format)?;
                    }
                    bar
                }
                None => {
                    let Some(tqdm) = self.tqdm(py)? else {
                        return Ok(());
                    };
                    let (format, total) = row.reading.drawn();
                    // Indented as its line is.
                    let desc = format!("{:width$}{}", "", row.label, width = 2 * row.depth);
                    let kwargs = PyDict::new(py);
                    kwargs.set_item("desc", desc)?;
                    kwargs.set_item("leave", false)?;
                    kwargs.set_item("position", position)?;
                    kwargs.set_item("bar_format", &format)?;
                    kwargs.set_item("total", total)?;
                    let made = tqdm.bind(py).call((), Some(&kwargs))?;
                    // Its clock starts where its scope opened. A disabled bar has no clock.
                    if let Some(now) = made.getattr_opt("start_t")? {
                        let now: f64 = now.extract()?;
                        made.setattr("start_t", now - row.opened.elapsed().as_secs_f64())?;
                    }
                    row.drawn = Some(Drawn {
                        bar: made.clone().unbind(),
                        shape: row.reading.shape(),
                        position,
                        at: Some(Instant::now()),
                        second: row.opened.elapsed().as_secs(),
                    });
                    made
                }
            };
            row.changed = false;
            let n = row.reading.count.map_or(0, |count| count.done);
            // Where the row stands, set and drawn at once, not stepped through `update`: tqdm
            // paces an update by the largest step it has seen, so a small step after a large one
            // would not draw, nor would a step back.
            bar.setattr("n", n)?;
            bar.call_method0("refresh")?;
        }
        Ok(())
    }

    // tqdm's bar class, imported once, at the first bar drawn: a call that draws none never pays
    // for the import. Only a missing tqdm means no bars; any other exception, a
    // `KeyboardInterrupt` included, propagates.
    fn tqdm(&self, py: Python<'_>) -> PyResult<Option<&Py<PyAny>>> {
        if let Some(tqdm) = self.tqdm.get() {
            return Ok(tqdm.as_ref());
        }
        let tqdm = match py.import("tqdm.auto") {
            Ok(auto) => Some(auto.getattr("tqdm")?.unbind()),
            Err(error) if tqdm_is_missing(py, &error) => None,
            Err(error) => return Err(error),
        };
        Ok(self.tqdm.get_or_init(|| tqdm).as_ref())
    }
}

/// What a sink that draws later holds until then, in the order it happened.
enum Queued {
    Line(Record),
    /// A row opening.
    Opened(u64, Opening),
    /// A row closing.
    Closed(u64),
}

/// A row as its scope opened.
struct Opening {
    parent: Option<u64>,
    level: Level,
    depth: usize,
    text: String,
}

/// The lines and row changes of a sink that draws on another thread than the one that
/// reports: lines and rows opening and closing queue up in order, beside each row's latest
/// readings, of which only the latest of each kind is drawn.
#[derive(Default)]
struct Pending(Mutex<Held>);

// Under one lock, so a row's reading is never taken before its opening.
#[derive(Default)]
struct Held {
    queue: Vec<Queued>,
    readings: HashMap<u64, Reading>,
}

impl Pending {
    fn line(&self, record: Record) {
        lock(&self.0).queue.push(Queued::Line(record));
    }

    /// A row's change. A row that closes takes its readings with it: its closing line says
    /// what there is to say.
    fn bar(&self, id: u64, bar: Bar) {
        let mut held = lock(&self.0);
        match bar {
            Bar::Opened {
                parent,
                level,
                depth,
                text,
            } => {
                let opening = Opening {
                    parent,
                    level,
                    depth,
                    text,
                };
                held.queue.push(Queued::Opened(id, opening));
            }
            Bar::Count { done, total, unit } => {
                let reading = held.readings.entry(id).or_default();
                reading.count = Some(Progress { done, total });
                reading.unit = unit;
            }
            Bar::Converging { estimate, tol } => {
                let convergence = Convergence { estimate, tol };
                held.readings.entry(id).or_default().convergence = Some(convergence);
            }
            Bar::Closed => {
                held.readings.remove(&id);
                held.queue.push(Queued::Closed(id));
            }
        }
    }

    /// What queued up, in order, and each open row's readings since the last take.
    fn take(&self) -> (Vec<Queued>, HashMap<u64, Reading>) {
        let Held { queue, readings } = std::mem::take(&mut *lock(&self.0));
        (queue, readings)
    }
}

// How long a row waits before it draws, so a short scope draws nothing.
const DELAY: Duration = Duration::from_millis(500);
// How often a row whose reading changed is drawn again, at most.
const PACE: Duration = Duration::from_millis(100);

// When the rows are written as lines, where nothing draws them: this long into the call, the
// `tick`-th time; after 10 s and 30 s, then each minute.
fn tick_at(tick: u32) -> Duration {
    match tick {
        0 => Duration::from_secs(10),
        1 => Duration::from_secs(30),
        later => Duration::from_secs(60) * (later - 1),
    }
}

// What a row shows of its scope: the latest count, with its unit, and the latest convergence it
// reported.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Reading {
    count: Option<Progress>,
    unit: Option<&'static str>,
    convergence: Option<Convergence>,
}

// A convergence, as a row and a line both say it.
fn converging(Convergence { estimate, tol }: Convergence) -> String {
    format!("estimate {estimate:.1e} → tol {tol:.0e}")
}

// Which format a row draws with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    // No reading: its time alone.
    Elapsed,
    Count,
    // A count whose total is unknown.
    OpenCount,
    Converging,
}

impl Reading {
    fn shape(&self) -> Shape {
        match (self.convergence, self.count.map(|count| count.total)) {
            (Some(_), _) => Shape::Converging,
            (None, Some(Some(_))) => Shape::Count,
            (None, Some(None)) => Shape::OpenCount,
            (None, None) => Shape::Elapsed,
        }
    }

    // tqdm's format and total for it: the row's label, what the scope reported, and its time. A share and the time left only for a count with a total: a convergence is not
    // linear and may go back, so it shows its values.
    fn drawn(&self) -> (String, Option<u64>) {
        // A unit is words of the library's; tqdm's format reads braces.
        let unit = match self.unit {
            Some(unit) => format!(" {}", unit.replace('{', "{{").replace('}', "}}")),
            None => String::new(),
        };
        match (self.convergence, self.count) {
            (Some(convergence), count) => {
                let counted = match count {
                    Some(_) => format!(", {{n_fmt}}{unit}"),
                    None => String::new(),
                };
                let format = format!(
                    "{{desc}}: {}{counted} [{{elapsed}}]",
                    converging(convergence)
                );
                (format, None)
            }
            (
                None,
                Some(Progress {
                    total: Some(total), ..
                }),
            ) => {
                let format = format!(
                    "{{desc}}: {{percentage:3.0f}}%|{{bar}}| {{n_fmt}}/{{total_fmt}}{unit} [{{elapsed}}<{{remaining}}]"
                );
                (format, Some(total))
            }
            (None, Some(Progress { total: None, .. })) => {
                let format = format!("{{desc}}: {{n_fmt}}{unit} [{{elapsed}}]");
                (format, None)
            }
            (None, None) => ("{desc} [{elapsed}]".to_string(), None),
        }
    }

    // As a line says it, after the row's label and its time.
    fn said(&self) -> String {
        let unit = self.unit.map_or(String::new(), |unit| format!(" {unit}"));
        let counted = self.count.map(|Progress { done, total }| match total {
            Some(total) => format!(", {done} of {total}{unit}"),
            None => format!(", {done}{unit}"),
        });
        let converging = self.convergence.map(|c| format!(", {}", converging(c)));
        converging.unwrap_or_default() + &counted.unwrap_or_default()
    }
}

// A row the console knows of: its scope's label and place in the tree, since when the scope is
// open, what it last reported, and, once drawn, tqdm's bar `B`.
struct Row<B> {
    parent: Option<u64>,
    level: Level,
    depth: usize,
    label: String,
    opened: Instant,
    reading: Reading,
    // Whether its reading changed since it was drawn.
    changed: bool,
    drawn: Option<Drawn<B>>,
}

// A row on the console: its bar, the shape and the line it was made for, when it was last drawn,
// unless it has to be drawn again whatever the pace, and the second of its clock it showed then.
struct Drawn<B> {
    bar: B,
    shape: Shape,
    position: usize,
    at: Option<Instant>,
    second: u64,
}

// A console's rows: by id, in the tree's order once asked for it, how many times their lines
// were written, and since when.
struct Rows<B> {
    rows: HashMap<u64, Row<B>>,
    order: Option<Vec<u64>>,
    ticks: u32,
    began: Instant,
}

impl<B> Default for Rows<B> {
    fn default() -> Self {
        Self::since(Instant::now())
    }
}

// A row's label: its scope's wording up to the first colon.
fn label(text: &str) -> &str {
    text.split_once(": ").map_or(text, |(named, _)| named)
}

impl<B> Rows<B> {
    fn since(began: Instant) -> Self {
        Self {
            rows: HashMap::new(),
            order: None,
            ticks: 0,
            began,
        }
    }

    fn open(&mut self, id: u64, opening: Opening) {
        let row = Row {
            parent: opening.parent,
            level: opening.level,
            depth: opening.depth,
            label: label(&opening.text).to_string(),
            opened: Instant::now(),
            reading: Reading::default(),
            changed: true,
            drawn: None,
        };
        self.rows.insert(id, row);
        self.order = None;
    }

    // The row's bar, if it was drawn.
    fn close(&mut self, id: u64) -> Option<B> {
        let row = self.rows.remove(&id)?;
        self.order = None;
        Some(row.drawn?.bar)
    }

    fn read(&mut self, id: u64, later: Reading) {
        let Some(row) = self.rows.get_mut(&id) else {
            return;
        };
        if later.count.is_some() {
            (row.reading.count, row.reading.unit) = (later.count, later.unit);
        }
        row.reading.convergence = later.convergence.or(row.reading.convergence);
        row.changed = true;
    }

    // The rows as the tree has them: a scope, then the scopes inside it in the order they opened.
    // Worked out again only after a row opened or closed.
    fn order(&mut self) -> &[u64] {
        let rows = &self.rows;
        self.order.get_or_insert_with(|| {
            let path = |mut id: u64| {
                let mut path = vec![id];
                while let Some(parent) = rows.get(&id).and_then(|row| row.parent) {
                    path.push(parent);
                    id = parent;
                }
                path.reverse();
                path
            };
            let mut paths: Vec<_> = rows.keys().map(|&id| path(id)).collect();
            paths.sort();
            paths
                .into_iter()
                .filter_map(|path| path.last().copied())
                .collect()
        })
    }

    // The rows open past `DELAY`, in the tree's order.
    fn due(&mut self) -> Vec<u64> {
        let mut due = self.order().to_vec();
        due.retain(|id| self.rows[id].opened.elapsed() >= DELAY);
        due
    }

    // The rows as lines, once each time a tick has passed: each open scope's label, its time and
    // what it last reported, where its line would be.
    fn said(&mut self) -> Vec<Record> {
        let at = self.began.elapsed();
        if at < tick_at(self.ticks) {
            return Vec::new();
        }
        while tick_at(self.ticks) <= at {
            self.ticks += 1;
        }
        self.order();
        let rows = &self.rows;
        let said = |&id: &u64| {
            let row = &rows[&id];
            let (running, reading) = (Seconds(row.opened.elapsed()), row.reading.said());
            Record {
                level: row.level,
                at,
                depth: row.depth,
                line: Line::Event,
                text: format!("{}: running for {running}{reading}", row.label),
            }
        };
        let order = self.order.as_deref().unwrap_or_default();
        order.iter().map(said).collect()
    }

    fn any_drawn(&self) -> bool {
        self.rows.values().any(|row| row.drawn.is_some())
    }
}

impl std::fmt::Debug for Console {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Console").finish_non_exhaustive()
    }
}

impl Sink for Console {
    fn record(&self, record: Record) {
        self.pending.line(record);
    }
    fn bar(&self, id: u64, bar: Bar) {
        self.pending.bar(id, bar);
    }
}

/// Whether importing tqdm failed because tqdm itself is not installed, rather than something
/// tqdm imports.
fn tqdm_is_missing(py: Python<'_>, error: &PyErr) -> bool {
    let missing = || error.value(py).getattr("name")?.extract::<String>();
    error.is_instance_of::<PyModuleNotFoundError>(py)
        && missing().is_ok_and(|name| name == "tqdm" || name == "tqdm.auto")
}

/// Whether stderr is a terminal or the call runs in a notebook. A stderr replaced by a stream
/// without `isatty` is no terminal.
fn interactive(py: Python<'_>) -> PyResult<bool> {
    let sys = py.import("sys")?;
    if sys.getattr("modules")?.contains("ipykernel")? {
        return Ok(true);
    }
    let Some(isatty) = sys.getattr("stderr")?.getattr_opt("isatty")? else {
        return Ok(false);
    };
    isatty.call0()?.extract()
}

/// One call's log into a Python logger, at the finest level the logger is enabled for, with
/// bars at `INFO` on a terminal or in a notebook, the log's lines kept above them without touching
/// the application's handlers. Pass its [`listener`](Self::listener) to the call and
/// [`drain`](Self::drain) it on the thread that holds the GIL: at each of
/// [`interruptible_with`]'s wakes, or once after a call that never released the GIL.
pub struct Logging {
    console: Arc<Console>,
    log: Option<Log<'static>>,
}

impl Logging {
    /// Into the logger `name`, read now.
    ///
    /// # Errors
    /// Python's, importing `logging` or `sys`, or asking the logger.
    pub fn new(py: Python<'_>, name: &str) -> PyResult<Self> {
        let (console, threshold, bars) = Console::new(py, name)?;
        let console = Arc::new(console);
        let log = threshold.map(|threshold| {
            let sink: Arc<dyn Sink> = Arc::clone(&console) as Arc<dyn Sink>;
            Log::new(sink, threshold, bars)
        });
        Ok(Self { console, log })
    }

    /// What hears the call: its log, or nothing where the logger keeps nothing.
    pub fn listener<S>(&self) -> &dyn Listen<S>
    where
        S: Reports + Display,
        S::Event: Display,
    {
        match &self.log {
            Some(log) => log,
            None => &(),
        }
    }

    /// Hands what the call logged so far to `logging` and `tqdm`.
    ///
    /// # Errors
    /// A handler's or tqdm's exception, or importing tqdm's, unless tqdm is not installed.
    pub fn drain(&self, py: Python<'_>) -> PyResult<()> {
        self.console.drain(py)
    }
}

impl std::fmt::Debug for Logging {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Logging")
            .field("console", &self.console)
            .finish_non_exhaustive()
    }
}

/// Runs `work` as [`interruptible_with`] does, under a `timeout` in seconds, its log going to the
/// logger `logger` as [`Logging`] writes it: the whole Python side of an instrumented call.
///
/// # Errors
/// The signal handler's exception, a handler's or tqdm's, a `ValueError` for a bad `timeout`,
/// else `work`'s error.
pub fn logged<S, T>(
    py: Python<'_>,
    logger: &str,
    timeout: Option<f64>,
    work: impl FnOnce(Control<'_, S>) -> PyResult<T> + Send,
) -> PyResult<T>
where
    S: Reports + Display,
    S::Event: Display,
    T: Send,
{
    let limits = Limits::new(timeout)?;
    let logging = Logging::new(py, logger)?;
    let done = interruptible_with(
        py,
        |py| logging.drain(py),
        |flag| {
            let interrupt = (&limits, flag);
            work(Control::new(&interrupt, logging.listener()))
        },
    );
    // Once a signal or a handler has raised, nothing drains the log: what the call logged as it
    // ended, and its bars' closing, are handed over here. The exception that interrupted it stands.
    if done.is_err() {
        let _ = logging.drain(py);
    }
    done
}

/// As [`logged`], on the calling thread, which keeps the GIL unless `work` releases it: for work
/// too short to be worth a thread of its own. A `timeout` still interrupts it; a signal waits for
/// its end, and so does its log.
///
/// # Errors
/// A handler's or tqdm's exception, a `ValueError` for a bad `timeout`, else `work`'s error.
pub fn logged_here<S, T>(
    py: Python<'_>,
    logger: &str,
    timeout: Option<f64>,
    work: impl FnOnce(Control<'_, S>) -> PyResult<T>,
) -> PyResult<T>
where
    S: Reports + Display,
    S::Event: Display,
{
    let limits = Limits::new(timeout)?;
    let logging = Logging::new(py, logger)?;
    let done = work(Control::new(&limits, logging.listener()));
    logging.drain(py)?;
    done
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Bar, Opening, Pending, Queued, Reading, Rows};
    use crate::{Convergence, Level, Progress};

    #[test]
    fn where_nothing_draws_the_rows_are_written_as_lines_at_each_tick() {
        // A call eleven seconds old: its first tick, at ten, has passed.
        let began = Instant::now() - Duration::from_secs(11);
        let mut rows: Rows<()> = Rows::since(began);
        let opening = |parent, level, depth, text: &str| Opening {
            parent,
            level,
            depth,
            text: text.to_string(),
        };
        // Opened out of the tree's order: a scope's rows follow it, whatever opened between.
        rows.open(1, opening(None, Level::Info, 0, "call"));
        rows.open(2, opening(Some(1), Level::Info, 1, "solve: tol = 1e-8"));
        rows.open(3, opening(Some(1), Level::Debug, 1, "phase: 2 items"));
        rows.open(4, opening(Some(2), Level::Debug, 2, "part 0"));
        let count = |done, total| Reading {
            count: Some(Progress { done, total }),
            unit: Some("items"),
            convergence: None,
        };
        rows.read(3, count(1, Some(2)));
        rows.read(4, count(7, None));
        let converging = Reading {
            convergence: Some(Convergence {
                estimate: 1e-4,
                tol: 1e-8,
            }),
            ..Reading::default()
        };
        rows.read(2, converging);
        let said: Vec<(Level, usize, String)> = (rows.said().into_iter())
            .map(|line| (line.level, line.depth, line.text))
            .collect();
        let texts: Vec<&str> = said.iter().map(|(_, _, text)| text.as_str()).collect();
        assert!(texts[0].starts_with("call: running for "), "{texts:?}");
        assert!(texts[1].starts_with("solve: running for "), "{texts:?}");
        assert!(
            texts[1].ends_with(", estimate 1.0e-4 → tol 1e-8"),
            "{texts:?}"
        );
        assert!(texts[2].starts_with("part 0: running for "), "{texts:?}");
        assert!(texts[2].ends_with(", 7 items"), "{texts:?}");
        assert!(texts[3].ends_with(", 1 of 2 items"), "{texts:?}");
        let placed: Vec<(Level, usize)> = said
            .iter()
            .map(|&(level, depth, _)| (level, depth))
            .collect();
        assert_eq!(
            placed,
            [
                (Level::Info, 0),
                (Level::Info, 1),
                (Level::Debug, 2),
                (Level::Debug, 1)
            ]
        );
        // Nothing more until the next tick, at thirty seconds.
        assert!(rows.said().is_empty());
    }

    #[test]
    fn on_a_terminal_without_tqdm_the_rows_are_written_as_lines() {
        use pyo3::types::PyAnyMethods;
        use pyo3::Python;

        // A terminal on stderr, no tqdm, and a logger that keeps its messages.
        let setup = pyo3::ffi::c_str!(
            r#"
import logging, sys, types

class NoTqdm:
    def find_spec(self, name, path, target=None):
        if name == "tqdm" or name.startswith("tqdm."):
            raise ModuleNotFoundError(f"No module named '{name}'", name=name)

sys.meta_path.insert(0, NoTqdm())
sys.modules.pop("tqdm", None), sys.modules.pop("tqdm.auto", None)
sys.stderr = types.SimpleNamespace(isatty=lambda: True, write=len, flush=lambda: None)

class Keeping(logging.Handler):
    def emit(self, record):
        kept.append(record.getMessage())

kept = []
logger = logging.getLogger("inflight-no-tqdm")
logger.setLevel(logging.INFO)
logger.propagate = False
logger.addHandler(Keeping())
"#
        );
        Python::initialize();
        let kept: Vec<String> = Python::attach(|py| {
            let scope = pyo3::types::PyDict::new(py);
            py.run(setup, Some(&scope), None)?;
            let (console, _, _) = super::Console::new(py, "inflight-no-tqdm")?;
            let opened = Bar::Opened {
                parent: None,
                level: Level::Info,
                depth: 0,
                text: "solve: 2 columns".to_string(),
            };
            console.pending.bar(1, opened);
            console.drain(py)?;
            // The row is past its delay, and the call past its first tick.
            {
                let mut rows = super::lock(&console.rows);
                let past = |by| Instant::now() - Duration::from_secs(by);
                rows.rows.get_mut(&1).expect("opened").opened = past(1);
                rows.began = past(11);
            }
            console.drain(py)?;
            scope.get_item("kept")?.extract()
        })
        .unwrap_or_else(|error| panic!("{error}"));
        assert!(
            kept.iter().any(|line| line.contains("solve: running for ")),
            "{kept:?}"
        );
    }

    #[test]
    fn a_row_s_reading_is_never_taken_before_its_opening() {
        let pending = Pending::default();
        let opened = || Bar::Opened {
            parent: None,
            level: Level::Info,
            depth: 0,
            text: String::new(),
        };
        let (done, total, unit) = (0, Some(1), None);
        std::thread::scope(|threads| {
            let reporter = threads.spawn(|| {
                for id in 0..200_000 {
                    pending.bar(id, opened());
                    pending.bar(id, Bar::Count { done, total, unit });
                }
            });
            let mut open = std::collections::HashSet::new();
            while !reporter.is_finished() {
                let (queue, readings) = pending.take();
                for queued in queue {
                    if let Queued::Opened(id, _) = queued {
                        open.insert(id);
                    }
                }
                for (id, _) in readings {
                    assert!(open.contains(&id), "row {id}");
                }
            }
        });
    }
}
