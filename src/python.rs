use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use pyo3::exceptions::{PyInterruptedError, PyKeyboardInterrupt, PyTimeoutError, PyValueError};
use pyo3::{Bound, Py, PyAny, PyErr, PyResult, Python};

use crate::observe::lock;
use crate::{
    Closed, Deadline, Ended, Flag, Interrupt, Interruption, Listen, Opened, Progress, Reports,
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

/// Hands a call's progress to a Python callable as `progress(done, total)`, on the thread that calls [`report`](Self::report).
///
/// A reused callback hears each call alone; if calls overlap, only the latest is heard, so give
/// overlapping calls separate callbacks.
pub struct ProgressCallback<S> {
    callback: Option<Py<PyAny>>,
    // Which scopes add up; `None` reports the call's own progress.
    counted: Option<fn(&S) -> bool>,
    seen: Mutex<Seen>,
    // The total stated up front, else the scopes' own.
    total: Option<u64>,
}

// The call being heard, under one lock, so a report and a call that opens never see each other half done.
#[derive(Default)]
struct Seen {
    generation: u64,
    // A slot per summed scope; the call's own progress is the one slot.
    slots: Vec<Progress>,
    // Set by each progress a scope reports; nothing is handed over before the first.
    moved: bool,
    // What the callable was last handed in this call, so a report that restates it calls nothing.
    reported: Option<(u64, Option<u64>)>,
}

// A later call can reuse the same index while an older listener still holds it.
#[derive(Clone, Copy)]
struct Slot {
    generation: u64,
    index: usize,
}

impl Seen {
    fn begin_call(&mut self) -> u64 {
        self.generation += 1;
        self.slots.clear();
        self.moved = false;
        self.reported = None;
        self.generation
    }

    // A fresh slot, nothing done.
    fn push(&mut self) -> Slot {
        self.slots.push(Progress {
            done: 0,
            total: None,
        });
        Slot {
            generation: self.generation,
            index: self.slots.len() - 1,
        }
    }
}

impl<S: Reports> ProgressCallback<S> {
    /// The call's own progress; without a callback, it hears nothing.
    pub fn new(callback: Option<Bound<'_, PyAny>>) -> Self {
        Self {
            callback: callback.map(Bound::unbind),
            counted: None,
            seen: Mutex::new(Seen::default()),
            total: None,
        }
    }

    /// The summed progress of every scope `counted` picks, at any depth, instead; the total grows as such scopes start, unless [`with_total`](Self::with_total) states it.
    pub fn summing(callback: Option<Bound<'_, PyAny>>, counted: fn(&S) -> bool) -> Self {
        Self {
            counted: Some(counted),
            ..Self::new(callback)
        }
    }

    /// The same listener, handing `total` over as the total in every report, whatever the scopes state: for a caller that knows the work in all before its stages start, so the total does not grow as later stages start. The caller states at least the work the counted scopes will report; `done` is handed over as they report it.
    #[must_use]
    pub fn with_total(self, total: u64) -> Self {
        Self {
            total: Some(total),
            ..self
        }
    }

    /// Calls the callable if a scope reported since the last report and what it would hand over changed; meant for [`interruptible_with`]'s `on_wake`, on one thread at a time.
    ///
    /// # Errors
    /// The callable's exception.
    pub fn report(&self, py: Python<'_>) -> PyResult<()> {
        let Some(callback) = &self.callback else {
            return Ok(());
        };
        let now = {
            let mut seen = lock(&self.seen);
            if !std::mem::take(&mut seen.moved) {
                return Ok(());
            }
            let slots = &seen.slots;
            let now = match (self.counted, self.total) {
                (None, stated) => (slots[0].done, stated.or(slots[0].total)),
                (Some(_), Some(stated)) => (slots.iter().map(|p| p.done).sum(), Some(stated)),
                (Some(_), None) => slots.iter().fold((0, Some(0)), |(done, total), p| {
                    (done + p.done, total.map(|t| t + p.total.unwrap_or(p.done)))
                }),
            };
            if seen.reported.replace(now) == Some(now) {
                return Ok(());
            }
            now
        };
        callback.call1(py, now).map(drop)
    }

    // A slot's progress, from what it holds; a slot a later call cleared is gone.
    fn set(&self, slot: Slot, progress: impl FnOnce(Progress) -> Option<Progress>) {
        let mut seen = lock(&self.seen);
        if slot.generation != seen.generation {
            return;
        }
        if let Some(progress) = progress(seen.slots[slot.index]) {
            seen.slots[slot.index] = progress;
            seen.moved = true;
        }
    }

    // A scope below the call's root: counted if picked, else only looked through.
    fn open_below(&self, generation: u64, scope: &S) -> Opened<'_, S> {
        match self.counted {
            Some(counted) if counted(scope) => {
                let mut seen = lock(&self.seen);
                if generation != seen.generation {
                    return Opened::Skip;
                }
                let slot = seen.push();
                Opened::With(Box::new(Counted { owner: self, slot }))
            }
            Some(_) => Opened::With(Box::new(Below {
                owner: self,
                generation,
            })),
            None => Opened::Skip,
        }
    }
}

impl<S> std::fmt::Debug for ProgressCallback<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgressCallback")
            .field("summing", &self.counted.is_some())
            .finish_non_exhaustive()
    }
}

// Asked only for a call's root, as it never answers `Same`: the scopes inside open through the child
// it returns. A root is never summed, and every call it hears reports its own progress into the one
// slot `report` reads.
impl<S: Reports> Listen<S> for ProgressCallback<S> {
    fn open(&self, _root: &S) -> Opened<'_, S> {
        if self.callback.is_none() {
            return Opened::Skip;
        }
        // A new call: nothing of the last one is handed over, and what it reports is handed over
        // even if the last call ended on the same numbers.
        let mut seen = lock(&self.seen);
        let generation = seen.begin_call();
        match self.counted {
            None => Opened::With(Box::new(Counted {
                owner: self,
                slot: seen.push(),
            })),
            Some(_) => Opened::With(Box::new(Below {
                owner: self,
                generation,
            })),
        }
    }
}

// A scope between the call and the counted ones: it only looks further down.
struct Below<'p, S> {
    owner: &'p ProgressCallback<S>,
    generation: u64,
}

impl<S: Reports> Listen<S> for Below<'_, S> {
    fn open(&self, scope: &S) -> Opened<'_, S> {
        self.owner.open_below(self.generation, scope)
    }
}

// A counted scope's progress, in its slot; a scope that completes counts as done.
struct Counted<'p, S> {
    owner: &'p ProgressCallback<S>,
    slot: Slot,
}

impl<S: Reports> Listen<S> for Counted<'_, S> {
    fn open(&self, scope: &S) -> Opened<'_, S> {
        self.owner.open_below(self.slot.generation, scope)
    }
    fn progress(&self, progress: Progress) {
        self.owner.set(self.slot, |_| Some(progress));
    }
    // A summed scope that completes counts as done; the call's own progress stands as reported.
    fn closed(&self, closed: Closed) {
        if closed.ended == Ended::Completed && self.owner.counted.is_some() {
            self.owner.set(self.slot, |seen| {
                seen.total.map(|total| Progress {
                    done: total,
                    total: Some(total),
                })
            });
        }
    }
}
