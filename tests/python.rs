use std::ffi::{CStr, CString};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyCFunction, PyDict, PyTuple};

use inflight::{run, Control, Interruption, Limits, Outcome, Reports, Scope};
mod common;
use common::CALL;

#[test]
fn a_timeout_must_be_a_duration() {
    Python::initialize();
    Python::attach(|py| {
        let error = Limits::new(Some(-1.0)).unwrap_err();
        assert!(error.is_instance_of::<PyValueError>(py));
    });
}

#[test]
fn a_spent_timeout_interrupts_the_call() {
    let limits = Limits::new(Some(0.0)).unwrap();
    let outcome = run(Control::new(&limits, &()), CALL, |call| call.check());
    assert_eq!(
        outcome,
        Outcome::Interrupted {
            reason: Interruption::Deadline,
            residue: ()
        }
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Call,
    Phase,
    Solve,
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Call => write!(f, "call"),
            Self::Phase => write!(f, "phase: 2 items"),
            Self::Solve => write!(f, "solve: tol = 1e-8"),
        }
    }
}

impl Reports for Step {
    type Event = String;
    fn name(&self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Phase => "phase",
            Self::Solve => "solve",
        }
    }
}

/// `body` in the interpreter; a Python error fails the test.
fn python<T>(body: impl FnOnce(Python<'_>) -> PyResult<T>) -> T {
    Python::initialize();
    Python::attach(body).unwrap_or_else(|error| panic!("{error}"))
}

/// Held by a test that sets the interpreter's `sys.stderr` or its `tqdm`, which every test shares.
fn interpreter() -> std::sync::MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A terminal on stderr and a `tqdm.auto` that writes down what is asked of its bars, each named
/// by its label and the line it is on.
const A_CONSOLE_WITH_TQDM: &CStr = pyo3::ffi::c_str!(
    r#"
import contextlib, logging, sys, types

events = []

class tqdm:
    def __init__(self, **kwargs):
        self.desc, self.n, self.total, self.start_t = kwargs["desc"], 0, kwargs["total"], 0.0
        self.bar_format, self.pos = kwargs["bar_format"], -kwargs["position"]
        events.append(f"open {self.desc.strip()} indent={len(self.desc) - len(self.desc.lstrip())} leave={kwargs['leave']}")
    def refresh(self):
        events.append(f"draw {self.desc.strip()} line={-self.pos} {self.n}/{self.total} {self.bar_format}")
    def clear(self):
        events.append(f"clear {self.desc.strip()}")
    def close(self):
        events.append(f"close {self.desc.strip()}")
    @classmethod
    def external_write_mode(cls):
        return contextlib.nullcontext()

package, auto = types.ModuleType("tqdm"), types.ModuleType("tqdm.auto")
package.__path__, auto.tqdm, auto.events = [], tqdm, events
sys.modules["tqdm"], sys.modules["tqdm.auto"] = package, auto
sys.stderr = types.SimpleNamespace(isatty=lambda: True, write=len, flush=lambda: None)
for bars in ["bars", "disabled", "broken", "redirected"]:
    logging.getLogger(f"inflight-{bars}").setLevel(logging.INFO)
"#
);

/// Waits until `reached`, however slow the machine: rows draw on the main thread as it comes to it.
fn wait_until(reached: impl Fn() -> bool) {
    let began = Instant::now();
    while !reached() {
        assert!(began.elapsed() < Duration::from_secs(20), "never reached");
        sleep(Duration::from_millis(5));
    }
}

/// Whether the console with tqdm wrote down an event that starts with `event`.
fn wrote(event: &str) -> bool {
    python(|py| {
        let events = py.import("tqdm.auto")?.getattr("events")?;
        let events: Vec<String> = events.extract()?;
        Ok(events.iter().any(|wrote| wrote.starts_with(event)))
    })
}

#[test]
fn a_console_draws_a_row_for_each_open_scope_with_what_the_scope_reports() {
    let _interpreter = interpreter();
    let events: Vec<String> = python(|py| {
        py.run(A_CONSOLE_WITH_TQDM, None, None)?;
        inflight::logged::<Step, ()>(py, "inflight-bars", None, |control| {
            let _ = run(control, Step::Call, |call| {
                call.within(Step::Phase, |phase| {
                    let items = phase.count(2, "items");
                    wait_until(|| wrote("draw phase line=1 0/2"));
                    items.advance(1);
                    wait_until(|| wrote("draw phase line=1 1/2"));
                    Ok::<(), Interruption>(())
                })?;
                call.within(Step::Solve, |solve| {
                    let target = solve.converge(1e-8);
                    target.estimate(1.0);
                    wait_until(|| wrote("draw solve line=1 0/None"));
                    // Both between two drains, which need the interpreter.
                    Python::attach(|_| {
                        target.estimate(1e-4);
                        solve.count(None, "steps").advance(3);
                    });
                    wait_until(|| wrote("draw solve line=1 3/None"));
                    Ok(())
                })
            });
            Ok(())
        })?;
        py.import("tqdm.auto")?.getattr("events")?.extract()
    });
    let of = |name: &str| -> Vec<&str> {
        let mine = |event: &&String| event.split(' ').nth(1) == Some(name);
        events.iter().filter(mine).map(String::as_str).collect()
    };
    // What a row showed in turn: one still open as its clock moves is drawn again as it was.
    let shown = |name: &str| -> Vec<&str> {
        let mut events = of(name);
        events.dedup();
        events
    };
    // The call reports nothing: its row is its label and its time, drawn again as its clock
    // moves, on the first line, until it closes.
    let call = of("call");
    assert_eq!(call[0], "open call indent=0 leave=False");
    assert!(call.len() > 3, "{call:?}");
    for drawn in &call[1..call.len() - 1] {
        assert_eq!(*drawn, "draw call line=0 0/None {desc} [{elapsed}]");
    }
    assert_eq!(call[call.len() - 1], "close call");
    // A count with a total: its share, the count in its unit, the time spent and left. Labelled
    // by the scope's wording up to its colon, indented as its line is, under the call's row.
    let count =
        "{desc}: {percentage:3.0f}%|{bar}| {n_fmt}/{total_fmt} items [{elapsed}<{remaining}]";
    assert_eq!(
        shown("phase"),
        [
            "open phase indent=2 leave=False".to_string(),
            format!("draw phase line=1 0/2 {count}"),
            format!("draw phase line=1 1/2 {count}"),
            "close phase".to_string(),
        ]
    );
    // A convergence shows its values, no share and no time left; a count beside it follows.
    let converging = |estimate: &str, counted: &str| {
        format!("{{desc}}: estimate {estimate} → tol 1e-8{counted} [{{elapsed}}]")
    };
    assert_eq!(
        shown("solve"),
        [
            "open solve indent=2 leave=False".to_string(),
            format!("draw solve line=1 0/None {}", converging("1.0e0", "")),
            format!(
                "draw solve line=1 3/None {}",
                converging("1.0e-4", ", {n_fmt} steps")
            ),
            "close solve".to_string(),
        ]
    );
}

/// One counted phase that stays open until `reached`.
fn a_call_with_a_bar(
    py: Python<'_>,
    logger: &str,
    reached: impl Fn(&Scope<'_, Step>) -> bool + Sync,
) -> PyResult<()> {
    inflight::logged::<Step, ()>(py, logger, None, |control| {
        let _ = run(control, Step::Call, |call| {
            call.within(Step::Phase, |phase| {
                let items = phase.count(2, "items");
                wait_until(|| reached(phase));
                items.advance(2);
                phase.check()
            })
        });
        Ok(())
    })
}

#[test]
fn a_stderr_without_isatty_is_no_terminal_and_the_call_runs() {
    let _interpreter = interpreter();
    python(|py| {
        py.run(A_CONSOLE_WITH_TQDM, None, None)?;
        let redirected = c"sys.stderr = types.SimpleNamespace(write=len, flush=lambda: None)";
        py.run(redirected, None, None)?;
        // Past the half second a row waits before it draws.
        let began = Instant::now();
        a_call_with_a_bar(py, "inflight-redirected", |_| {
            began.elapsed() > Duration::from_millis(700)
        })
    });
}

#[test]
fn a_disabled_tqdm_draws_nothing_and_the_call_runs() {
    let _interpreter = interpreter();
    python(|py| {
        py.run(A_CONSOLE_WITH_TQDM, None, None)?;
        // As tqdm leaves a bar made with `disable=True` or under `TQDM_DISABLE=1`: its
        // constructor returns before it sets the bar's clock.
        let disabled = pyo3::ffi::c_str!(
            r#"
class Disabled:
    def __init__(self, **kwargs):
        self.disable, self.n, self.total = True, 0, kwargs["total"]
        events.append("made")
    def refresh(self):
        pass
    def clear(self):
        pass
    def close(self):
        pass
    @classmethod
    def external_write_mode(cls):
        return contextlib.nullcontext()

sys.modules["tqdm.auto"].tqdm = Disabled
"#
        );
        py.run(disabled, None, None)?;
        a_call_with_a_bar(py, "inflight-disabled", |_| wrote("made"))
    });
}

#[test]
fn a_tqdm_that_fails_to_import_is_not_taken_for_one_that_is_missing() {
    let _interpreter = interpreter();
    let raised = python(|py| {
        py.run(A_CONSOLE_WITH_TQDM, None, None)?;
        // An installed tqdm that lacks a dependency of its own.
        let broken = pyo3::ffi::c_str!(
            r#"
import os, tempfile

broken = tempfile.mkdtemp()
os.mkdir(os.path.join(broken, "tqdm"))
open(os.path.join(broken, "tqdm", "__init__.py"), "w").close()
with open(os.path.join(broken, "tqdm", "auto.py"), "w") as auto:
    auto.write("import a_dependency_tqdm_lacks\n")
del sys.modules["tqdm"], sys.modules["tqdm.auto"]
sys.path.insert(0, broken)
"#
        );
        py.run(broken, None, None)?;
        // Importing it raises, which interrupts the call.
        let outcome = a_call_with_a_bar(py, "inflight-broken", |phase| phase.check().is_err());
        py.run(
            c"sys.path.remove(broken); del sys.modules['tqdm']",
            None,
            None,
        )?;
        Ok(outcome.map_err(|error| error.to_string()))
    });
    assert_eq!(
        raised,
        Err("ModuleNotFoundError: No module named 'a_dependency_tqdm_lacks'".to_string())
    );
}

/// The logger `name` with one handler that keeps each line, without its time, in its `lines`, and
/// then runs `then`, Python that reads the line as `line`.
fn keeping<'py>(py: Python<'py>, name: &str, then: &str) -> PyResult<Bound<'py, PyAny>> {
    let script = format!(
        r#"
import logging

class Keeping(logging.Handler):
    def emit(self, record):
        line = record.getMessage().split("] ", 1)[1].split(" in ")[0]
        self.lines.append(line)
        {then}

handler = Keeping()
handler.lines = []
logger = logging.getLogger("{name}")
logger.setLevel(logging.INFO)
logger.propagate = False
logger.addHandler(handler)
"#
    );
    let scope = PyDict::new(py);
    py.run(&CString::new(script).unwrap(), Some(&scope), None)?;
    Ok(scope.get_item("handler")?.expect("the script made it"))
}

const RAISES_ON_STOP: &str =
    r#"if line.strip() == "stop": raise RuntimeError("the handler failed")"#;

/// What `work` logged to the logger `name` and the handler's exception that ended it.
fn raised_and_kept(
    name: &str,
    work: impl FnOnce(Control<'_, Step>) + Send,
) -> (String, Vec<String>) {
    python(|py| {
        let handler = keeping(py, name, RAISES_ON_STOP)?;
        let outcome = inflight::logged::<Step, ()>(py, name, None, |control| {
            work(control);
            Ok(())
        });
        let raised = outcome.expect_err("the handler raised").to_string();
        Ok((raised, handler.getattr("lines")?.extract()?))
    })
}

#[test]
fn an_interrupted_call_s_log_reaches_its_logger_to_its_last_line() {
    // The handler's exception interrupts the call, as a signal's would.
    let (raised, lines) = raised_and_kept("inflight-tail", |control| {
        let _ = run(control, Step::Call, |call| {
            call.within(Step::Phase, |phase| -> Result<(), Interruption> {
                phase.info(|| "stop".to_string());
                loop {
                    phase.check()?;
                    sleep(Duration::from_millis(1));
                }
            })
        });
    });
    assert_eq!(raised, "RuntimeError: the handler failed");
    // What the call logged as it ended is not lost with its last wakes.
    assert_eq!(
        lines,
        [
            "call",
            "  phase: 2 items",
            "    stop",
            "  phase interrupted",
            "call interrupted"
        ]
    );
}

#[test]
fn the_lines_handed_over_with_one_a_handler_fails_on_still_reach_the_logger() {
    // The call ends before the first wake: its whole log is handed over at once.
    let (raised, lines) = raised_and_kept("inflight-batch", |control| {
        let _ = run(control, Step::Call, |call| {
            call.info(|| "stop".to_string());
            call.info(|| "after".to_string());
            Ok::<(), Interruption>(())
        });
    });
    assert_eq!(raised, "RuntimeError: the handler failed");
    assert_eq!(lines, ["call", "  stop", "  after", "call done"]);
}

#[test]
fn a_handler_that_drains_again_finds_the_drain_at_work_and_returns() {
    let lines: Vec<String> = python(|py| {
        let handler = keeping(py, "inflight-again", "self.drain_again()")?;
        let logging = Arc::new(inflight::Logging::new(py, "inflight-again")?);
        let inner = Arc::clone(&logging);
        let drain_again = PyCFunction::new_closure(
            py,
            None,
            None,
            move |args: &Bound<'_, PyTuple>, _: Option<&Bound<'_, PyDict>>| inner.drain(args.py()),
        )?;
        handler.setattr("drain_again", drain_again)?;
        let listener = Control::listening(logging.listener());
        let _ = run(listener, Step::Call, |call| {
            call.info(|| "line".to_string());
            Ok::<(), Interruption>(())
        });
        logging.drain(py)?;
        handler.getattr("lines")?.extract()
    });
    assert_eq!(lines, ["call", "  line", "call done"]);
}

#[test]
fn trace_gets_its_name_unless_the_application_named_the_level() {
    python(|py| {
        let logging = py.import("logging")?;
        let named =
            || -> PyResult<String> { logging.call_method1("getLevelName", (5,))?.extract() };
        assert_eq!(named()?, "Level 5");
        inflight::name_trace_level(py)?;
        assert_eq!(named()?, "TRACE");
        logging.call_method1("addLevelName", (5, "FINEST"))?;
        inflight::name_trace_level(py)?;
        assert_eq!(named()?, "FINEST");
        Ok(())
    });
}
