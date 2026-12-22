use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use inflight::{run, Control, Interruption, Limits, Outcome};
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
