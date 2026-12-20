//! The control a caller builds.

use inflight::{run, Control, ControlRef, Flag, Interruption, Listen, Opened, Outcome};
mod common;
use common::{AsOne, Named, CALL};

// A built control's one listener stands beside `()`, which skips every scope.
#[test]
fn a_listener_beside_one_that_skips_hears_its_scopes_alone() {
    let heard = AsOne::default();
    let pair = ((), &heard);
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
