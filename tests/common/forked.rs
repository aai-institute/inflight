//! A forked child that must end well. Python forks: `fork` is unsafe in Rust.

use std::panic::{catch_unwind, AssertUnwindSafe};

use pyo3::prelude::*;

/// Runs `f` in a forked child, which a hang ends by SIGALRM, and fails unless it returns.
pub fn in_a_child(py: Python<'_>, when: &str, f: impl FnOnce()) {
    let os = py.import("os").expect("imports os");
    let child: i32 = (os.call_method0("fork"))
        .and_then(|pid| pid.extract())
        .expect("forks");
    if child == 0 {
        let alarm = py
            .import("signal")
            .and_then(|signal| signal.call_method1("alarm", (10,)));
        let failed = alarm.is_err() || catch_unwind(AssertUnwindSafe(f)).is_err();
        // Ends the child here, without the parent's exit handlers.
        let _ = os.call_method1("_exit", (i32::from(failed),));
    }
    let (_, status): (i32, i32) = os
        .call_method1("waitpid", (child, 0))
        .and_then(|ended| ended.extract())
        .expect("waits for the child");
    assert_eq!(status, 0, "the wait status of the child forked {when}");
}
