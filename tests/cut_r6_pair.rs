use std::panic::{catch_unwind, AssertUnwindSafe};

use inflight::{run, Control, Interruption, Listen, Opened, Reports};
mod common;
use common::Recorder;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Out(&'static str);
impl Reports for Out {
    type Event = ();
    fn name(&self) -> &'static str {
        self.0
    }
}

struct PanicsOnOpen;
impl Listen<Out> for PanicsOnOpen {
    fn open(&self, scope: &Out) -> Opened<'_, Out> {
        if scope.0 == "block" {
            panic!("open")
        }
        Opened::Same
    }
}

#[test]
fn a_pair_whose_second_panics_in_open_leaves_no_open_scope_recorded() {
    let (forward, outbox) = Recorder::<Out>::new();
    let pair = (&forward, PanicsOnOpen);
    let caught = catch_unwind(AssertUnwindSafe(|| {
        run(Control::new(&(), &pair), Out("call"), |call| {
            call.within(Out("block"), |_| Ok::<_, Interruption>(()))
        })
    }));
    assert!(caught.is_err());
    let record = outbox.record();
    assert!(record.closed.is_some(), "the call opened, never closed");
    assert!(!record.children.is_empty(), "{record:?}");
    for (name, child) in &record.children {
        assert!(child.closed.is_some(), "{name:?} opened, never closed");
    }
}
