use std::sync::Mutex;

use inflight::{run, Control, Interruption, Listen, Progress, Reports};

#[derive(Clone, Copy, Debug, PartialEq)]
enum A {
    Call,
    Part,
}
impl Reports for A {
    type Event = u64;
    fn name(&self) -> &'static str {
        match self {
            A::Call => "call",
            A::Part => "part",
        }
    }
}

#[derive(Default)]
struct Seen(Mutex<Vec<u64>>);
impl Listen<A> for Seen {
    fn progress(&self, progress: Progress) {
        self.0.lock().unwrap().push(progress.done);
    }
}

// A resumed call starts from its residue's count, then advances.
#[test]
fn advance_continues_from_reported_progress() {
    let seen = Seen::default();
    let _ = run(Control::new(&(), &seen), A::Call, |call| {
        call.within(A::Part, |scope| {
            scope.progress(500, Some(1000));
            scope.advance(1, Some(1000));
            Ok::<(), Interruption>(())
        })
    });
    assert_eq!(*seen.0.lock().unwrap(), vec![500, 501]);
}
