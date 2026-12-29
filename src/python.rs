use std::collections::HashMap;
use std::fmt::Display;
use std::ops::ControlFlow;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use pyo3::exceptions::{
    PyInterruptedError, PyKeyboardInterrupt, PyModuleNotFoundError, PyTimeoutError, PyValueError,
};
use pyo3::types::{PyAnyMethods, PyDict, PyDictMethods};
use pyo3::{Bound, Py, PyAny, PyErr, PyResult, Python};

use crate::log::{Bar, Log, Record, Sink};
use crate::observe::lock;
use crate::{
    Control, Convergence, Deadline, Flag, Interrupt, Interruption, Level, Listen, Progress, Reports,
};

/// How long a signal may wait for the main thread to notice it.
const SIGNAL_POLL: Duration = Duration::from_millis(50);

/// Runs `work` beside the main thread with the GIL released; an exception from a signal handler interrupts it.
///
/// Where the OS refuses a thread for `work`, it runs on the main thread, still with the GIL released, and a signal waits for its end: `work` that only a signal ends never does.
///
/// A signal handler must not fork and return in the child: the thread that runs `work` does not exist there, so the call never ends.
///
/// # Errors
/// The signal handler's exception, else `work`'s error.
///
/// # Panics
/// Resumes `work`'s panic; a panic in a signal handler interrupts `work` and resumes once it ends, ahead of `work`'s own.
pub fn interruptible<T: Send>(
    py: Python<'_>,
    work: impl FnOnce(&Flag) -> PyResult<T> + Send,
) -> PyResult<T> {
    interruptible_with(py, |_| Ok(()), work)
}

/// As [`interruptible`], and runs `on_wake` on the main thread after each signal check and once after `work` ends; its error interrupts `work` too. Once a signal handler or `on_wake` raises or panics, `on_wake` runs no more. Where the OS refuses a thread for `work`, the only wake is the one after it ends, so `work` that waits for a wake never ends.
///
/// Neither `on_wake` nor a signal handler may fork and return in the child: the thread that runs `work` does not exist there, so the call never ends.
///
/// # Errors
/// The signal handler's or `on_wake`'s exception, else `work`'s error.
///
/// # Panics
/// Resumes `work`'s panic; a panic in `on_wake` or a signal handler interrupts `work` and resumes once it ends, ahead of `work`'s own.
pub fn interruptible_with<T: Send>(
    py: Python<'_>,
    mut on_wake: impl FnMut(Python<'_>) -> PyResult<()>,
    work: impl FnOnce(&Flag) -> PyResult<T> + Send,
) -> PyResult<T> {
    let (flag, done) = (Flag::new(), Done::default());
    // In a slot, as a refused thread drops the closure it was to run.
    let work = Mutex::new(Some(work));
    let run = || {
        // Dropped as `work` returns or unwinds, so a panic still wakes the main thread to resume it.
        let _finish = Finish(&done);
        let work = lock(&work).take().expect("runs once");
        work(&flag)
    };
    thread::scope(|scope| {
        let worker = thread::Builder::new()
            .spawn_scoped(scope, run)
            // Refused: `work` ends here, before the one wake below.
            .map_err(|_| py.detach(|| catch_unwind(AssertUnwindSafe(run))));
        // What the wakes raised, or the panic of one, held until `work` ends.
        let mut woke = Ok(Ok(()));
        loop {
            // Read before waking, so the last wake sees everything `work` reported.
            let finished = *done.lock();
            if let Ok(Ok(())) = woke {
                // The signal check too: it resumes a panic that a handler raises.
                let mut reason = Interruption::Signal;
                woke = catch_unwind(AssertUnwindSafe(|| {
                    py.check_signals()?;
                    reason = Interruption::Requested;
                    on_wake(py)
                }));
                if !matches!(woke, Ok(Ok(()))) {
                    flag.raise(reason);
                }
            }
            if finished {
                break;
            }
            py.detach(|| done.wait(SIGNAL_POLL));
        }
        // Without the GIL, which the thread may still want as it ends.
        let result = worker.map_or_else(|ran| ran, |worker| py.detach(|| worker.join()));
        let woke = woke.unwrap_or_else(|panic| resume_unwind(panic));
        woke.and(result.unwrap_or_else(|panic| resume_unwind(panic)))
    })
}

/// Whether the work is done, and the main thread's wait for it.
///
/// Made for each call, not `thread::park_timeout`: on macOS a thread that has parked cannot park
/// again in a child its process forks, which dies there of SIGTRAP (#117).
#[derive(Default)]
struct Done {
    done: Mutex<bool>,
    changed: Condvar,
}

impl Done {
    fn lock(&self) -> MutexGuard<'_, bool> {
        self.done.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns once the work is done, or after `timeout`.
    fn wait(&self, timeout: Duration) {
        let _ = self
            .changed
            .wait_timeout_while(self.lock(), timeout, |done| !*done);
    }
}

// Marks the work done and wakes the main thread when dropped.
struct Finish<'a>(&'a Done);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        *self.0.lock() = true;
        self.0.changed.notify_one();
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
    // `tqdm.auto.tqdm`, imported at the first row drawn; `None` inside without tqdm.
    tqdm: Option<Option<Py<PyAny>>>,
    pending: Arc<Pending>,
    rows: Rows,
}

impl Console {
    // Into the logger `name`, with the call's log at the finest level it is enabled for, if any;
    // it keeps rows at `INFO` and finer.
    fn new(py: Python<'_>, name: &str) -> PyResult<(Self, Option<Log<'static>>)> {
        let logger = py.import("logging")?.call_method1("getLogger", (name,))?;
        // As `logging` decides, `disabled` loggers and `logging.disable` included.
        let mut threshold = None;
        for level in [Level::Warn, Level::Info, Level::Debug, Level::Trace] {
            let enabled = logger.call_method1("isEnabledFor", (python_level(level),))?;
            if enabled.extract()? {
                threshold = Some(level);
            }
        }
        // Rows are drawn on a terminal or in a notebook.
        let rows = threshold >= Some(Level::Info) && interactive(py)?;
        let console = Self {
            logger: logger.unbind(),
            tqdm: None,
            pending: Arc::default(),
            rows: Rows::default(),
        };
        let sink = Arc::clone(&console.pending);
        let log = threshold.map(|threshold| Log::new(sink, threshold, rows));
        Ok((console, log))
    }

    // Hands what is pending to `tqdm` and `logging`, then draws the rows; the first exception is the
    // error.
    fn drain(&mut self, py: Python<'_>) -> PyResult<()> {
        let mut raised = Ok(());
        let Held { queue, readings } = std::mem::take(&mut *lock(&self.pending.0));
        let mut lines = Vec::new();
        for queued in queue {
            match queued {
                Queued::Line(record) => lines.push(record),
                Queued::Opened(row) => self.rows.open(row),
                Queued::Closed(id) => {
                    if let Some(bar) = self.rows.close(id) {
                        raised = raised.and(close(bar.bind(py)));
                    }
                }
            }
        }
        for (id, reading) in readings {
            self.rows.read(id, reading);
        }
        raised.and(self.write(py, lines)).and(self.draw(py))
    }

    // Lines to the application's handlers, up to the first that raises, a Ctrl-C included. The
    // rows are cleared first and drawn again after, so the lines stay above them. Not in tqdm's
    // `external_write_mode`: it holds tqdm's lock, which a handler that writes through tqdm takes
    // under its own.
    fn write(&mut self, py: Python<'_>, lines: Vec<Record>) -> PyResult<()> {
        if lines.is_empty() {
            return Ok(());
        }
        let mut cleared = Ok(());
        for row in &mut self.rows.rows {
            if let Some(drawn) = &row.drawn {
                cleared = cleared.and(drawn.bar.bind(py).call_method0("clear").map(drop));
                row.changed = true;
            }
        }
        let logger = self.logger.bind(py);
        let logged = lines.into_iter().try_for_each(|record| {
            let line = (python_level(record.level), record.to_string());
            logger.call_method1("log", line).map(drop)
        });
        cleared.and(logged)
    }

    // The rows open past their delay, each on the line the tree gives it: a row is made where it
    // has none, moved where the rows above it changed, and drawn again where its reading changed
    // or its clock moved.
    fn draw(&mut self, py: Python<'_>) -> PyResult<()> {
        let past = |row: &&mut Row| row.opened.elapsed() >= DELAY;
        let mut due: Vec<_> = self.rows.rows.iter_mut().filter(past).collect();
        if due.is_empty() {
            return Ok(());
        }
        if self.tqdm.is_none() {
            self.tqdm = Some(import_tqdm(py)?);
        }
        let Some(Some(tqdm)) = &self.tqdm else {
            return Ok(());
        };
        // Every row that moves is cleared where it stood before any is drawn where it goes.
        for (position, row) in due.iter_mut().enumerate() {
            // A row that gains or loses a total is made anew.
            let bounded = row.reading.total().is_some();
            if let Some(old) = row.drawn.take_if(|drawn| drawn.bounded != bounded) {
                close(old.bar.bind(py))?;
            }
            if let Some(drawn) = row.drawn.as_mut().filter(|d| d.position != position) {
                let bar = drawn.bar.bind(py);
                bar.call_method0("clear")?;
                // tqdm keeps a position it was given as its negative.
                bar.setattr("pos", -(position as i64))?;
                drawn.position = position;
                row.changed = true;
            }
        }
        for (position, row) in due.into_iter().enumerate() {
            // Its clock reads whole seconds since its scope opened: drawn as each passes, so every
            // row's clock moves with the others'.
            let second = row.opened.elapsed().as_secs();
            let drawn = row.drawn.as_ref().map(|drawn| drawn.second);
            if !row.changed && drawn == Some(second) {
                continue;
            }
            let (format, total) = (row.reading.format(), row.reading.total());
            let bar = match &mut row.drawn {
                Some(drawn) => {
                    drawn.second = second;
                    let bar = drawn.bar.bind(py).clone();
                    bar.setattr("total", total)?;
                    bar.setattr("bar_format", format)?;
                    bar
                }
                None => {
                    // Indented as its line is.
                    let desc = format!("{:width$}{}", "", row.label, width = 2 * row.depth);
                    let kwargs = PyDict::new(py);
                    kwargs.set_item("desc", desc)?;
                    kwargs.set_item("leave", false)?;
                    kwargs.set_item("position", position)?;
                    kwargs.set_item("bar_format", format)?;
                    kwargs.set_item("total", total)?;
                    let made = tqdm.bind(py).call((), Some(&kwargs))?;
                    // Its clock starts where its scope opened. A disabled bar has no clock.
                    if let Some(now) = made.getattr_opt("start_t")? {
                        let now: f64 = now.extract()?;
                        made.setattr("start_t", now - row.opened.elapsed().as_secs_f64())?;
                    }
                    row.drawn = Some(Drawn {
                        bar: made.clone().unbind(),
                        bounded: total.is_some(),
                        position,
                        second,
                    });
                    made
                }
            };
            row.changed = false;
            // Where the row stands, set and drawn at once, not stepped through `update`: tqdm
            // paces an update by the largest step it has seen, so a small step after a large one
            // would not draw, nor would a step back.
            bar.setattr("n", row.reading.count.map_or(0, |count| count.done))?;
            bar.call_method0("refresh")?;
        }
        Ok(())
    }
}

// Without its total: in a notebook tqdm keeps a bar that closes short of it, in red.
fn close(bar: &Bound<'_, PyAny>) -> PyResult<()> {
    bar.setattr("total", bar.py().None())?;
    bar.call_method0("close").map(drop)
}

// tqdm's bar class, `None` where tqdm or a module it needs is missing; any other exception, a `KeyboardInterrupt`
// included, propagates.
fn import_tqdm(py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
    match py.import("tqdm.auto") {
        Ok(auto) => Ok(Some(auto.getattr("tqdm")?.unbind())),
        Err(error) if error.is_instance_of::<PyModuleNotFoundError>(py) => Ok(None),
        Err(error) => Err(error),
    }
}

// What the threads that report hold for the one that draws, in the order it happened.
enum Queued {
    Line(Record),
    Opened(Row),
    Closed(u64),
}

// The log's sink: lines and rows opening and closing queue up in order, beside each open row's
// latest readings, of which only the latest of each kind is drawn.
#[derive(Default)]
struct Pending(Mutex<Held>);

// Under one lock, so a row's reading is never taken before its opening.
#[derive(Default)]
struct Held {
    queue: Vec<Queued>,
    readings: HashMap<u64, Reading>,
}

impl Sink for Pending {
    fn record(&self, record: Record) {
        lock(&self.0).queue.push(Queued::Line(record));
    }
    fn bar(&self, id: u64, bar: Bar) {
        let mut held = lock(&self.0);
        match bar {
            Bar::Opened {
                parent,
                depth,
                text,
            } => {
                // Labelled by its scope's wording up to the first colon.
                let label = text.split_once(": ").map_or(&*text, |(named, _)| named);
                let row = Row {
                    id,
                    parent,
                    depth,
                    label: label.to_string(),
                    opened: Instant::now(),
                    reading: Reading::default(),
                    changed: true,
                    drawn: None,
                };
                held.queue.push(Queued::Opened(row));
            }
            Bar::Count(count) => held.readings.entry(id).or_default().count = Some(count),
            Bar::Converging(convergence) => {
                held.readings.entry(id).or_default().convergence = Some(convergence);
            }
            Bar::Closed => held.queue.push(Queued::Closed(id)),
        }
    }
}

// How long a row waits before it draws, so a short scope draws nothing.
const DELAY: Duration = Duration::from_millis(500);

// What a row shows of its scope: the latest count and the latest convergence it reported.
#[derive(Clone, Copy, Default)]
struct Reading {
    count: Option<Progress>,
    convergence: Option<Convergence>,
}

impl Reading {
    // The total tqdm draws a share and the time left of: a convergence is not linear and may go
    // back, so beside one it draws neither.
    fn total(&self) -> Option<u64> {
        match self.convergence {
            Some(_) => None,
            None => self.count?.total,
        }
    }

    // tqdm's format for it: the row's label, what the scope reported, and its time.
    fn format(&self) -> String {
        // A unit is words of the library's; tqdm's format reads braces.
        let unit = (self.count).map(|count| count.unit.replace('{', "{{").replace('}', "}}"));
        if let (Some(unit), Some(_)) = (&unit, self.total()) {
            return format!("{{desc}}: {{percentage:3.0f}}%|{{bar}}| {{n_fmt}}/{{total_fmt}} {unit} [{{elapsed}}<{{remaining}}]");
        }
        let converging = (self.convergence).map(|Convergence { estimate, tol }| {
            format!("estimate {estimate:.1e} → tol {tol:.0e}")
        });
        let counted = unit.map(|unit| format!("{{n_fmt}} {unit}"));
        let says: Vec<_> = converging.into_iter().chain(counted).collect();
        match says.is_empty() {
            true => "{desc} [{elapsed}]".to_string(),
            false => format!("{{desc}}: {} [{{elapsed}}]", says.join(", ")),
        }
    }
}

// A row the console knows of: its scope's label and place in the tree, since when the scope is
// open, what it last reported, and, once drawn, tqdm's bar.
struct Row {
    id: u64,
    parent: Option<u64>,
    depth: usize,
    label: String,
    opened: Instant,
    reading: Reading,
    // Whether its reading changed since it was drawn.
    changed: bool,
    drawn: Option<Drawn>,
}

// A row on the console: its bar, whether that has a total, the line it is on, and the second of
// its clock it last showed.
struct Drawn {
    bar: Py<PyAny>,
    bounded: bool,
    position: usize,
    second: u64,
}

// A console's rows as the tree has them, a scope, then the scopes inside it in the order they
// opened.
#[derive(Default)]
struct Rows {
    rows: Vec<Row>,
}

impl Rows {
    fn at(&self, id: u64) -> Option<usize> {
        self.rows.iter().position(|row| row.id == id)
    }

    // After the rows inside its parent, which are those below the parent that sit deeper.
    fn open(&mut self, row: Row) {
        let at = match row.parent.and_then(|parent| self.at(parent)) {
            Some(parent) => {
                let depth = self.rows[parent].depth;
                let inside = self.rows[parent + 1..].iter();
                parent + 1 + inside.take_while(|row| row.depth > depth).count()
            }
            None => self.rows.len(),
        };
        self.rows.insert(at, row);
    }

    // The row's bar, if it was drawn.
    fn close(&mut self, id: u64) -> Option<Py<PyAny>> {
        let at = self.at(id)?;
        Some(self.rows.remove(at).drawn?.bar)
    }

    fn read(&mut self, id: u64, later: Reading) {
        if let Some(at) = self.at(id) {
            let row = &mut self.rows[at];
            row.reading.count = later.count.or(row.reading.count);
            row.reading.convergence = later.convergence.or(row.reading.convergence);
            row.changed = true;
        }
    }
}

/// Whether stderr is a terminal or the call runs in a notebook's kernel, not one that merely has
/// `ipykernel` imported. A stderr replaced by a stream without `isatty`, or closed, is no terminal.
fn interactive(py: Python<'_>) -> PyResult<bool> {
    let sys = py.import("sys")?;
    let modules = sys.getattr("modules")?;
    if let Ok(kernel) = modules.get_item("ipykernel.kernelapp") {
        let app = kernel.getattr("IPKernelApp")?;
        if app.call_method0("initialized")?.is_truthy()? {
            return Ok(true);
        }
    }
    let stderr = sys.getattr("stderr")?;
    Ok(stderr
        .call_method0("isatty")
        .and_then(|tty| tty.extract())
        .unwrap_or(false))
}

/// Runs `work` as [`interruptible_with`] does, under a `timeout` in seconds, its log going to the
/// Python logger `logger`: the whole Python side of an instrumented call. The log is kept at the
/// finest level the logger is enabled for. At `INFO` or finer each open scope has a row, drawn by
/// tqdm on a terminal or in a notebook; on a terminal the log's lines stay above the rows. The
/// application's handlers are untouched. The rows start at the console's first line, where a tqdm bar of the
/// application's own is drawn over. Where the OS refuses a thread for `work`, a `timeout` still
/// interrupts it; a signal waits for its end, and so does its log.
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
    let (mut console, log) = Console::new(py, logger)?;
    let listen: &dyn Listen<S> = log.as_ref().map_or(&(), |log| log);
    let done = catch_unwind(AssertUnwindSafe(|| {
        interruptible_with(
            py,
            |py| console.drain(py),
            |flag| work(Control::new(&(&limits, flag), listen)),
        )
    }));
    // Once a signal or a handler has raised, no wake drains the log: what the call logged as it
    // ended, and its bars' closing, are handed over here. What interrupted it, or its panic, stands.
    let _ = console.drain(py);
    done.unwrap_or_else(|panic| resume_unwind(panic))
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
    let (mut console, log) = Console::new(py, logger)?;
    let listen: &dyn Listen<S> = log.as_ref().map_or(&(), |log| log);
    let done = catch_unwind(AssertUnwindSafe(|| work(Control::new(&limits, listen))));
    let drained = console.drain(py);
    let done = done.unwrap_or_else(|panic| resume_unwind(panic));
    drained.and(done)
}
