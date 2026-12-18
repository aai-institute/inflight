use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use pyo3::exceptions::{PyInterruptedError, PyKeyboardInterrupt, PyTimeoutError, PyValueError};
use pyo3::types::{PyAnyMethods, PyDict, PyDictMethods};
use pyo3::{Bound, Py, PyAny, PyErr, PyResult, Python};

use crate::log::{Bar, Log, Record, Sink};
use crate::observe::lock;
use crate::{
    Control, Deadline, Flag, Interrupt, Interruption, Level, Listen, Opened, Reports, Tally,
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

/// Hands a call's progress to a Python callable as `progress(done, total)`, on the thread that calls [`report`](Self::report): a [`Tally`] it polls.
///
/// A reused callback hears each call alone; if calls overlap, only the latest is heard, so give
/// overlapping calls separate callbacks.
pub struct ProgressCallback<S> {
    callback: Option<Py<PyAny>>,
    tally: Tally<S>,
}

impl<S: Reports> ProgressCallback<S> {
    /// The call's own progress; without a callback, it hears nothing.
    pub fn new(callback: Option<Bound<'_, PyAny>>) -> Self {
        Self::from_tally(callback, Tally::new())
    }

    /// Sums selected scopes as [`Tally::summing`] does. Each unknown total contributes
    /// the scope's current `done` unless [`with_total`](Self::with_total) sets a fixed total.
    pub fn summing(callback: Option<Bound<'_, PyAny>>, counted: fn(&S) -> bool) -> Self {
        Self::from_tally(callback, Tally::summing(counted))
    }

    /// The count `tally` keeps, handed to `callback`; without a callback, it hears nothing.
    pub fn from_tally(callback: Option<Bound<'_, PyAny>>, tally: Tally<S>) -> Self {
        Self {
            callback: callback.map(Bound::unbind),
            tally,
        }
    }

    /// The same listener, handing `total` over as the total in every report, whatever the scopes state (see [`Tally::with_total`]).
    #[must_use]
    pub fn with_total(self, total: u64) -> Self {
        Self {
            tally: self.tally.with_total(total),
            ..self
        }
    }

    /// Calls the callable if a scope reported since the last report and what it would hand over changed; meant for [`interruptible_with`]'s `on_wake`, on one thread at a time.
    ///
    /// # Errors
    /// The callable's exception.
    pub fn report(&self, py: Python<'_>) -> PyResult<()> {
        match (&self.callback, self.tally.poll()) {
            (Some(callback), Some(now)) => callback.call1(py, now).map(drop),
            _ => Ok(()),
        }
    }
}

impl<S> std::fmt::Debug for ProgressCallback<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgressCallback")
            .field("tally", &self.tally)
            .finish_non_exhaustive()
    }
}

impl<S: Reports> Listen<S> for ProgressCallback<S> {
    fn open(&self, root: &S) -> Opened<'_, S> {
        match self.callback {
            None => Opened::Skip,
            Some(_) => self.tally.open(root),
        }
    }
}

/// How long a bar waits before it draws, so a short call draws nothing: tqdm's `delay`.
const BAR_DELAY: f64 = 0.5;

/// What a bar shows: its scope's wording, the share done, and the time spent and left.
const BAR_FORMAT: &str = "{desc}: {percentage:3.0f}%|{bar}| [{elapsed}<{remaining}]";

/// Python's level for `level`: `WARNING`, `INFO`, `DEBUG`, and 5, unnamed, for trace.
#[must_use]
pub const fn python_level(level: Level) -> u32 {
    match level {
        Level::Warn => 30,
        Level::Info => 20,
        Level::Debug => 10,
        Level::Trace => 5,
    }
}

/// A call's log into a Python logger, and its bars on the console: lines and bar changes queue up
/// on whichever thread reports them, and [`drain`](Self::drain) hands them to `logging` and to
/// `tqdm` on the thread that holds the GIL.
pub struct Console {
    logger: Py<PyAny>,
    threshold: Option<Level>,
    /// `tqdm.auto.tqdm`, where bars draw: at `INFO` or below, on a terminal or in a notebook, with
    /// tqdm installed.
    bars: Option<Py<PyAny>>,
    lines: Mutex<Vec<Record>>,
    changes: Mutex<Vec<(u64, Bar)>>,
    drawn: Mutex<BTreeMap<u64, Py<PyAny>>>,
}

impl Console {
    /// Into the logger `name`; its effective level is the threshold. Bars draw at `INFO` or below
    /// on a terminal or in a notebook, where tqdm is installed; without it the lines still go out.
    ///
    /// # Errors
    /// Python's, importing `logging` or reading the logger.
    pub fn new(py: Python<'_>, name: &str) -> PyResult<Self> {
        let logger = py.import("logging")?.call_method1("getLogger", (name,))?;
        let effective: u32 = logger.call_method0("getEffectiveLevel")?.extract()?;
        let threshold = [Level::Trace, Level::Debug, Level::Info, Level::Warn]
            .into_iter()
            .find(|&level| python_level(level) >= effective);
        let bars = match threshold >= Some(Level::Info) && interactive(py)? {
            true => py
                .import("tqdm.auto")
                .and_then(|auto| auto.getattr("tqdm"))
                .ok()
                .map(Bound::unbind),
            false => None,
        };
        Ok(Self {
            logger: logger.unbind(),
            threshold,
            bars,
            lines: Mutex::new(Vec::new()),
            changes: Mutex::new(Vec::new()),
            drawn: Mutex::new(BTreeMap::new()),
        })
    }

    /// Hands what queued up to `logging` and `tqdm`; meant for [`interruptible_with`]'s `on_wake`.
    ///
    /// # Errors
    /// A handler's or tqdm's exception.
    pub fn drain(&self, py: Python<'_>) -> PyResult<()> {
        let lines = std::mem::take(&mut *lock(&self.lines));
        let mut drawn = lock(&self.drawn);
        if !lines.is_empty() {
            let logger = self.logger.bind(py);
            let write = |lines: Vec<Record>| {
                lines.into_iter().try_for_each(|record| {
                    let level = python_level(record.level);
                    logger
                        .call_method1("log", (level, record.to_string()))
                        .map(drop)
                })
            };
            match (&self.bars, drawn.is_empty()) {
                // The bars cleared while the application's handlers write, redrawn after: the
                // lines stay above the bars and no handler is replaced.
                (Some(tqdm), false) => {
                    let mode = tqdm.bind(py).call_method0("external_write_mode")?;
                    mode.call_method0("__enter__")?;
                    let written = write(lines);
                    let none = py.None();
                    mode.call_method1("__exit__", (&none, &none, &none))?;
                    written?;
                }
                _ => write(lines)?,
            }
        }
        let changes = std::mem::take(&mut *lock(&self.changes));
        for (id, change) in changes {
            match change {
                Bar::Opened { text, total } => {
                    let kwargs = PyDict::new(py);
                    kwargs.set_item("total", total)?;
                    kwargs.set_item("desc", text)?;
                    kwargs.set_item("delay", BAR_DELAY)?;
                    kwargs.set_item("leave", false)?;
                    // A share, not a count: a bar's units are the scope's own (columns, or a
                    // residual's way to `tol`), which its wording names.
                    kwargs.set_item("bar_format", BAR_FORMAT)?;
                    if let Some(tqdm) = &self.bars {
                        drawn.insert(id, tqdm.bind(py).call((), Some(&kwargs))?.unbind());
                    }
                }
                Bar::Moved { done } => {
                    if let Some(bar) = drawn.get(&id) {
                        let bar = bar.bind(py);
                        let n: u64 = bar.getattr("n")?.extract()?;
                        if done > n {
                            bar.call_method1("update", (done - n,))?;
                        }
                    }
                }
                Bar::Closed => {
                    if let Some(bar) = drawn.remove(&id) {
                        bar.bind(py).call_method0("close")?;
                    }
                }
            }
        }
        Ok(())
    }
}

impl std::fmt::Debug for Console {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Console")
            .field("threshold", &self.threshold)
            .field("bars", &self.bars.is_some())
            .finish_non_exhaustive()
    }
}

impl Sink for Console {
    fn threshold(&self) -> Option<Level> {
        self.threshold
    }
    fn record(&self, record: Record) {
        lock(&self.lines).push(record);
    }
    fn draws_bars(&self) -> bool {
        self.bars.is_some()
    }
    fn bar(&self, id: u64, bar: Bar) {
        lock(&self.changes).push((id, bar));
    }
}

/// Whether stderr is a terminal or the call runs in a notebook.
fn interactive(py: Python<'_>) -> PyResult<bool> {
    let sys = py.import("sys")?;
    if sys.getattr("modules")?.contains("ipykernel")? {
        return Ok(true);
    }
    let stderr = sys.getattr("stderr")?;
    Ok(!stderr.is_none() && stderr.call_method0("isatty")?.extract()?)
}

/// Runs `work` as [`interruptible_with`] does, under a `timeout` in seconds, its log going to the
/// logger `logger` at that logger's level, with bars at `INFO` on a terminal or in a notebook, the
/// log's lines kept above them without touching the application's handlers: the whole Python side
/// of an instrumented call.
///
/// # Errors
/// The signal handler's exception, a handler's, a `ValueError` for a bad `timeout`, else `work`'s
/// error.
pub fn logged<S, T>(
    py: Python<'_>,
    logger: &str,
    timeout: Option<f64>,
    work: impl FnOnce(Control<'_, S>) -> PyResult<T> + Send,
) -> PyResult<T>
where
    S: Reports + std::fmt::Display,
    S::Event: std::fmt::Display,
    T: Send,
{
    let limits = Limits::new(timeout)?;
    let console = Console::new(py, logger)?;
    interruptible_with(
        py,
        |py| console.drain(py),
        |flag| {
            let interrupt = (&limits, flag);
            let log = Log::new(&console);
            let listen: &dyn Listen<S> = match &log {
                Some(log) => log,
                None => &(),
            };
            work(Control::new(&interrupt, listen))
        },
    )
}
