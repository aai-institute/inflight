use inflight::{run, try_run, Control, Ended, Interruption, Outcome, Reports};
mod common;
use common::Recorder;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct P(&'static str);
impl Reports for P {
    type Event = ();
    fn name(&self) -> &'static str {
        self.0
    }
}

// A library entry point with a fast path that never starts a call.
fn solve(control: Control<'_, P>, n: usize) -> Result<Outcome<()>, Interruption> {
    if n == 0 {
        return Ok(Outcome::Completed(()));
    }
    try_run(control, P("inner"), |call| {
        call.check()?;
        Ok(())
    })
}

// How the nested call's scope ended, if the library started one.
fn nested_end(n: usize) -> Option<Ended> {
    let (fwd, outbox) = Recorder::<P>::new();
    let out = run(Control::new(&(), &fwd), P("outer"), |call| {
        call.nest(|control| solve(control, n))?;
        Ok(())
    });
    assert_eq!(out, Outcome::Completed(()));
    let record = outbox.record();
    assert_eq!(record.closed.unwrap().ended, Ended::Completed);
    record.children.first().map(|(scope, child)| {
        assert_eq!(*scope, P("inner"));
        child.closed.unwrap().ended
    })
}

#[test]
fn nest_with_a_call_completes() {
    assert_eq!(nested_end(3), Some(Ended::Completed));
}

#[test]
fn nest_whose_library_skips_the_call_opens_no_scope() {
    assert_eq!(nested_end(0), None);
}

#[test]
fn nest_whose_body_fails_after_the_call_keeps_the_calls_end() {
    #[derive(Debug)]
    struct Mine;
    #[derive(Debug)]
    enum E {
        Interruption(Interruption),
        Mine(Mine),
    }
    impl From<Interruption> for E {
        fn from(reason: Interruption) -> Self {
            E::Interruption(reason)
        }
    }
    impl inflight::Interrupting for E {
        fn interruption(&self) -> Option<Interruption> {
            match self {
                E::Interruption(reason) => Some(*reason),
                E::Mine(_) => None,
            }
        }
    }
    let (fwd, outbox) = Recorder::<P>::new();
    let out = try_run(Control::new(&(), &fwd), P("outer"), |call| {
        call.nest(|control| {
            solve(control, 3)?;
            Err::<(), E>(E::Mine(Mine))
        })
    });
    assert!(matches!(out, Err(E::Mine(_))));
    let record = outbox.record();
    assert_eq!(record.closed.unwrap().ended, Ended::Failed);
    // The nested scope is the inner call's root, which completed before the body failed.
    assert_eq!(record.children[0].1.closed.unwrap().ended, Ended::Completed);
}
