//! Runs without the test harness: Python delivers signals only on the main thread.

use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use pyo3::exceptions::{PyKeyboardInterrupt, PyValueError};
use pyo3::panic::PanicException;
use pyo3::prelude::*;
use pyo3::types::PyDict;

use inflight::{Interrupt, Interruption};

fn main() {
    Python::initialize();
    Python::attach(|py| {
        // Embedded Python starts without handlers; a timer thread raises SIGINT once the work runs.
        // raise_signal, not os.kill: on Windows os.kill terminates the process instead of signalling it.
        py.run(
            c"import signal, threading\n\
              signal.signal(signal.SIGINT, signal.default_int_handler)\n\
              threading.Timer(0.1, signal.raise_signal, (signal.SIGINT,)).start()",
            None,
            None,
        )
        .expect("installs the handler and the timer");
        let started = Instant::now();
        let stopped = inflight::interruptible(py, |control| {
            while control.check().is_continue() {
                if started.elapsed() > Duration::from_secs(5) {
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(true)
        });
        let err = stopped.expect_err("the handler's exception is raised");
        assert!(err.is_instance_of::<PyKeyboardInterrupt>(py), "{err}");
        let latency = started.elapsed();
        assert!(latency < Duration::from_secs(1), "{latency:?}");
        println!("signal: KeyboardInterrupt after {latency:?}");

        // The last wake runs after `work` ends, so it sees everything `work` sent.
        let (sent, received) = mpsc::channel();
        let mut seen = Vec::new();
        inflight::interruptible_with(
            py,
            |_| {
                seen.extend(received.try_iter());
                Ok(())
            },
            |_| {
                sent.send(7).expect("received");
                Ok(())
            },
        )
        .expect("nothing raises");
        assert_eq!(seen, [7]);

        // The work's own error is raised as it is.
        let own = inflight::interruptible(py, |_| Err::<(), _>(PyValueError::new_err("own")));
        let err = own.expect_err("the work's exception is raised");
        assert!(err.is_instance_of::<PyValueError>(py), "{err}");

        // A raising wake interrupts `work` and its exception is raised.
        let (started, stopped) = (Instant::now(), AtomicBool::new(false));
        let raised = inflight::interruptible_with(
            py,
            |_| match started.elapsed() > Duration::from_millis(100) {
                true => Err(PyValueError::new_err("enough")),
                false => Ok(()),
            },
            |control| {
                while control.check().is_continue() {
                    if started.elapsed() > Duration::from_secs(5) {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                stopped.store(true, Ordering::Relaxed);
                Ok(())
            },
        );
        let err = raised.expect_err("the wake's exception is raised");
        assert!(err.is_instance_of::<PyValueError>(py), "{err}");
        assert!(
            stopped.load(Ordering::Relaxed),
            "the wake's error interrupted the work"
        );

        // A panic in `work` resumes on the caller instead of hanging it.
        let panic = panic_of(|| {
            let _ = inflight::interruptible(py, |_| -> PyResult<()> { panic!("work's own panic") });
        });
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"work's own panic"));

        // A panic in `on_wake` interrupts `work`, so it resumes too instead of waiting on a `work` that never ends.
        let panic = panic_of(|| {
            let _ = inflight::interruptible_with(
                py,
                |_| panic!("wake's own panic"),
                |control| {
                    while control.check().is_continue() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Ok(())
                },
            );
        });
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"wake's own panic"));

        // So does a panic a signal handler raises, as one that calls a panicking extension does.
        let globals = PyDict::new(py);
        globals
            .set_item("Panic", py.get_type::<PanicException>())
            .expect("sets the exception");
        py.run(
            c"import signal, threading\n\
              def handler(*_): raise Panic(\"handler's own panic\")\n\
              signal.signal(signal.SIGINT, handler)\n\
              threading.Timer(0.1, signal.raise_signal, (signal.SIGINT,)).start()",
            Some(&globals),
            None,
        )
        .expect("installs the handler and the timer");
        let mut reason = None;
        let panic = panic_of(|| {
            let _ = inflight::interruptible(py, |control| {
                while reason.is_none() {
                    std::thread::sleep(Duration::from_millis(1));
                    reason = control.check().break_value();
                }
                Ok(())
            });
        });
        assert_eq!(
            panic.downcast_ref::<String>().map(String::as_str),
            Some("handler's own panic")
        );
        assert_eq!(reason, Some(Interruption::Signal));

        #[cfg(unix)]
        waits_in_a_forked_child(py);
    });
}

/// A child forked after the calls above, which waited on this thread, can wait too (#117).
#[cfg(unix)]
fn waits_in_a_forked_child(py: Python<'_>) {
    // The timers may still be ending, and a fork copies whatever lock they hold.
    py.run(
        c"import threading\n\
          for thread in threading.enumerate():\n\
          \x20   if isinstance(thread, threading.Timer): thread.join()",
        None,
        None,
    )
    .expect("joins the timers");
    let os = py.import("os").expect("imports os");
    let child = os.call_method0("fork").expect("forks");
    if child.extract::<i32>().expect("a pid") == 0 {
        // A hung child dies of SIGALRM.
        let alarm = py
            .import("signal")
            .and_then(|signal| signal.call_method1("alarm", (5,)));
        let waited = inflight::interruptible(py, |_| {
            std::thread::sleep(Duration::from_millis(100));
            Ok(7)
        });
        let failed = alarm.is_err() || !matches!(waited, Ok(7));
        if failed {
            eprintln!("signal: in the child: alarm {alarm:?}, wait {waited:?}");
        }
        // Ends the child here, without the parent's exit handlers.
        let _ = os.call_method1("_exit", (i32::from(failed),));
    }
    let (_, status): (i32, i32) = os
        .call_method1("waitpid", (child, 0))
        .and_then(|ended| ended.extract())
        .expect("waits for the child");
    assert_eq!(status, 0, "the forked child's wait status");
}

/// The panic `f` ends in, without the default hook's report of it; a hang of `f` fails the test after 5 s.
fn panic_of(f: impl FnOnce()) -> Box<dyn Any + Send> {
    let (finished, watched) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if let Err(RecvTimeoutError::Timeout) = watched.recv_timeout(Duration::from_secs(5)) {
            eprintln!("signal: the call hung");
            std::process::exit(1);
        }
    });
    let hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let panicked = panic::catch_unwind(AssertUnwindSafe(f));
    panic::set_hook(hook);
    drop(finished);
    // Gone before a later fork, which would copy whatever lock it held.
    watchdog.join().expect("the watchdog ends");
    panicked.expect_err("f panics")
}
