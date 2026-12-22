use std::ops::ControlFlow;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use pyo3::exceptions::{PyInterruptedError, PyKeyboardInterrupt, PyTimeoutError, PyValueError};
use pyo3::{PyErr, PyResult, Python};

use crate::{Deadline, Flag, Interrupt, Interruption};

/// How long a signal may wait for the main thread to notice it.
const SIGNAL_POLL: Duration = Duration::from_millis(50);

/// Runs `work` beside the main thread with the GIL released; an exception from a signal handler interrupts it.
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

/// As [`interruptible`], and runs `on_wake` on the main thread after each signal check and once after `work` ends; its error interrupts `work` too. Once a signal handler or `on_wake` raises or panics, `on_wake` runs no more.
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
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            // Dropped as `work` returns or unwinds, so a panic still wakes the main thread to resume it.
            let _finish = Finish(&done);
            work(&flag)
        });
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
        let result = py.detach(|| worker.join());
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
