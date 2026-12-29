//! Runs without the test harness: Python delivers signals only on the main thread.

use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use pyo3::exceptions::{PyKeyboardInterrupt, PyTimeoutError, PyValueError};
use pyo3::panic::PanicException;
use pyo3::prelude::*;
use pyo3::types::PyDict;

use inflight::{Control, Flag, Interrupt, Interruption, Reports};

#[cfg(unix)]
#[path = "common/forked.rs"]
mod forked;
#[cfg(unix)]
use forked::in_a_child;

/// Set where this binary tests a call whose thread the OS refuses.
const REFUSED: &str = "INFLIGHT_TEST_REFUSED";

fn main() {
    Python::initialize();
    if std::env::var_os(REFUSED).is_some() {
        return Python::attach(runs_here_without_a_thread);
    }
    // In a process of its own: std reads the stack size once, and 1 PiB is more than any address space holds.
    let refused = Command::new(std::env::current_exe().expect("this binary"))
        .env(REFUSED, "1")
        .env("RUST_MIN_STACK", (1_u64 << 50).to_string())
        .status()
        .expect("starts itself");
    assert!(refused.success(), "without a thread: {refused}");
    Python::attach(|py| {
        interrupts_soon(py);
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

/// The one scope of a logged call.
struct Call;

impl std::fmt::Display for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("call")
    }
}

impl Reports for Call {
    type Event = String;
    fn name(&self) -> &'static str {
        "call"
    }
}

/// Python's own Ctrl-C handler, which embedded Python starts without, and a timer thread that raises SIGINT once the work runs.
fn interrupts_soon(py: Python<'_>) {
    // raise_signal, not os.kill: on Windows os.kill terminates the process instead of signalling it.
    py.run(
        c"import signal, threading\n\
          signal.signal(signal.SIGINT, signal.default_int_handler)\n\
          threading.Timer(0.1, signal.raise_signal, (signal.SIGINT,)).start()",
        None,
        None,
    )
    .expect("installs the handler and the timer");
}

/// Where the OS refuses the thread, `work` runs on this one without the GIL, and the one wake after it sees what it sent and the signal (#155).
fn runs_here_without_a_thread(py: Python<'_>) {
    let spawned = std::thread::Builder::new().spawn(|| ());
    assert!(spawned.is_err(), "the OS refuses a thread");

    let here = std::thread::current().id();
    let (sent, received) = mpsc::channel();
    let mut wakes = Vec::new();
    let ran = inflight::interruptible_with(
        py,
        |_| {
            wakes.push(received.try_iter().collect::<Vec<_>>());
            Ok(())
        },
        |_| {
            sent.send(7).expect("received");
            Ok(std::thread::current().id())
        },
    );
    assert_eq!(ran.expect("nothing raises"), here);
    assert_eq!(wakes, [[7]]);

    // The timer's thread needs the GIL to raise the signal while the work runs.
    interrupts_soon(py);
    let signalled = inflight::interruptible(py, |_| {
        std::thread::sleep(Duration::from_millis(500));
        Ok(())
    });
    let err = signalled.expect_err("the handler's exception is raised");
    assert!(err.is_instance_of::<PyKeyboardInterrupt>(py), "{err}");

    // A timeout needs no wake.
    let started = Instant::now();
    let timed_out = inflight::logged(py, "refused", Some(0.05), |control: Control<'_, Call>| {
        let outcome = inflight::run(control, Call, |call| {
            while started.elapsed() < Duration::from_secs(5) {
                call.check()?;
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        });
        Ok(outcome.into_result()?)
    });
    let err = timed_out.expect_err("the timeout interrupts the work");
    assert!(err.is_instance_of::<PyTimeoutError>(py), "{err}");

    let mut woken = false;
    let panic = panic_of(|| {
        let wake = |_: Python<'_>| {
            woken = true;
            Ok(())
        };
        let work = |_: &Flag| -> PyResult<()> { panic!("work's own panic") };
        let _ = inflight::interruptible_with(py, wake, work);
    });
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"work's own panic"));
    assert!(
        woken,
        "the wake after the work runs before its panic resumes"
    );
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
    in_a_child(py, "after the calls above", || {
        let waited = inflight::interruptible(py, |_| {
            std::thread::sleep(Duration::from_millis(100));
            Ok(7)
        });
        assert!(matches!(waited, Ok(7)), "{waited:?}");
    });
}

/// The panic `f` ends in, without the default hook's report of it; a hang of `f` fails the test after 5 s.
fn panic_of(f: impl FnOnce()) -> Box<dyn Any + Send> {
    let (finished, watched) = mpsc::channel::<()>();
    // With a stack size of its own, so it starts where `RUST_MIN_STACK` has the OS refuse others.
    let watchdog = std::thread::Builder::new().stack_size(1 << 20);
    let watchdog = watchdog.spawn(move || {
        if let Err(RecvTimeoutError::Timeout) = watched.recv_timeout(Duration::from_secs(5)) {
            eprintln!("signal: the call hung");
            std::process::exit(1);
        }
    });
    let watchdog = watchdog.expect("the watchdog starts");
    let hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let panicked = panic::catch_unwind(AssertUnwindSafe(f));
    panic::set_hook(hook);
    drop(finished);
    // Gone before a later fork, which would copy whatever lock it held.
    watchdog.join().expect("the watchdog ends");
    panicked.expect_err("f panics")
}
