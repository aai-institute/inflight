//! A scope's events by level, and the control a caller builds.

use std::sync::Mutex;

use inflight::{run, Control, ControlRef, Flag, Interruption, Level, Listen, Opened, Outcome};
mod common;
use common::{AsOne, Named, CALL};

/// Every report of the scopes it hears, as one line each, in order.
#[derive(Default)]
struct Lines(Mutex<Vec<String>>);

impl Lines {
    fn heard(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
    fn push(&self, line: String) {
        self.0.lock().unwrap().push(line);
    }
}

impl Listen<Named> for Lines {
    fn hears(&self, level: Level) -> bool {
        level <= Level::Debug
    }
    fn event(&self, level: Level, event: &u64) {
        self.push(format!("{level:?} {event}"));
    }
}

#[test]
fn an_event_is_heard_at_the_level_its_method_names() {
    let lines = Lines::default();
    run(ControlRef::listening(&lines), CALL, |call| {
        call.warn(|| 1);
        call.info(|| 2);
        call.debug(|| 3);
        call.trace(|| unreachable!("nothing hears trace"));
        Ok(())
    });
    assert_eq!(lines.heard(), ["Warn 1", "Info 2", "Debug 3"]);
}

#[test]
fn a_built_control_hears_no_more_than_its_listeners() {
    let lines = Lines::default();
    run(&Control::new().observed_by(&lines), CALL, |call| {
        assert!(!call.hears(Level::Trace));
        call.debug(|| 3);
        call.trace(|| unreachable!("nothing hears trace"));
        Ok(())
    });
    assert_eq!(lines.heard(), ["Debug 3"]);
}

// A built control's one listener stands beside `()`, which skips every scope.
#[test]
fn a_listener_beside_one_that_skips_hears_its_scopes_alone() {
    let lines = Lines::default();
    let pair = ((), &lines);
    let Opened::With(root) = pair.open(&CALL) else {
        panic!("the listener hears the root");
    };
    assert!(matches!(root.open(&Named("part")), Opened::Same));
}

#[test]
fn a_control_is_heard_by_every_listener_and_interrupted_by_any_token() {
    let (first, second) = (AsOne::default(), AsOne::default());
    let (quiet, raised) = (Flag::new(), Flag::new());
    let control = Control::new()
        .observed_by(&first)
        .interruptible_by(&quiet)
        .observed_by(&second)
        .interruptible_by(&raised);
    let work = |call: &inflight::Scope<'_, Named>| {
        call.progress(1, Some(2));
        call.check()
    };
    assert_eq!(run(&control, CALL, work), Outcome::Completed(()));
    raised.raise(Interruption::Requested);
    let interrupted = Outcome::Interrupted {
        reason: Interruption::Requested,
        residue: (),
    };
    assert_eq!(run(&control, CALL, work), interrupted);
    for heard in [&first, &second] {
        assert_eq!(heard.progress(), [(1, Some(2)), (1, Some(2))]);
        assert_eq!(heard.closes(), 2);
    }
}

// An entry point that adds a listener and a token of its own to the control it was handed.
#[test]
fn a_callee_adds_to_the_control_it_was_handed() {
    fn solve<'c>(control: impl Into<ControlRef<'c, Named>>, own: &AsOne, stop: &Flag) -> bool {
        let control = control.into().observed_by(own).interruptible_by(stop);
        let outcome = control.run(CALL, |call| {
            call.progress(1, Some(1));
            call.check()
        });
        outcome == Ok(Outcome::Completed(()))
    }
    let (callers, own, stop) = (AsOne::default(), AsOne::default(), Flag::new());
    let control = Control::new().observed_by(&callers);
    assert!(solve(&control, &own, &stop));
    stop.raise(Interruption::Requested);
    assert!(!solve(&control, &own, &stop));
    assert_eq!(callers.progress(), own.progress());
    assert_eq!(own.progress().len(), 2);
}
