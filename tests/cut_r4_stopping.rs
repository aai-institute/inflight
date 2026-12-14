use inflight::{try_run, Control, Flag, Interrupting, Interruption, Outcome, Reports};

#[derive(Clone, Copy, Debug, PartialEq)]
struct A;
impl Reports for A {
    type Event = u64;
    fn name(&self) -> &'static str {
        "a"
    }
}

#[derive(Debug)]
enum Lossy {
    Own,
}
impl From<Interruption> for Lossy {
    fn from(_: Interruption) -> Self {
        Lossy::Own
    }
}
impl Interrupting for Lossy {
    fn interruption(&self) -> Option<Interruption> {
        None
    }
}

// From<Interruption> and interruption() disagree: the call's interruption would surface, silently, as the algorithm's own error.
#[test]
#[cfg_attr(debug_assertions, should_panic(expected = "Interrupting"))]
fn disagreeing_interrupting_is_caught() {
    let flag = Flag::default();
    flag.raise(Interruption::Requested);
    let result: Result<Outcome<()>, Lossy> = try_run(Control::new(&flag, &()), A, |call| {
        call.within(A, |scope| {
            scope.check()?;
            Ok(())
        })
    });
    assert!(matches!(result, Err(Lossy::Own)));
}
