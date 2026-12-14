use std::sync::Mutex;
use std::thread;

use inflight::{
    try_run, Closed, Control, Ended, Flag, Interrupting, Interruption, Listen, Opened, Outcome,
    Reports, Scope,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Named(&'static str);

impl Reports for Named {
    type Event = ();
    fn name(&self) -> &'static str {
        self.0
    }
}

#[derive(Debug, PartialEq)]
enum Failure {
    Bad,
    Interrupted(Interruption),
}

impl From<Interruption> for Failure {
    fn from(reason: Interruption) -> Self {
        Failure::Interrupted(reason)
    }
}

impl Interrupting for Failure {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Failure::Interrupted(reason) => Some(*reason),
            Failure::Bad => None,
        }
    }
}

#[derive(Default)]
struct Ends(Mutex<Vec<(&'static str, Ended)>>);

struct End<'e>(&'e Ends, &'static str);

impl Listen<Named> for Ends {
    fn open(&self, scope: &Named) -> Opened<'_, Named> {
        Opened::With(Box::new(End(self, scope.0)))
    }
}

impl Listen<Named> for End<'_> {
    fn open(&self, scope: &Named) -> Opened<'_, Named> {
        self.0.open(scope)
    }
    fn closed(&self, closed: Closed) {
        self.0 .0.lock().unwrap().push((self.1, closed.ended));
    }
}

fn blocks(call: &Scope<'_, Named>, flag: &Flag) -> Result<(), Failure> {
    thread::scope(|threads| {
        let a = threads.spawn(|| {
            call.within(Named("a"), |a| {
                flag.raise(Interruption::Signal);
                a.check().map_err(Failure::from)
            })
        });
        let a = a.join().unwrap();
        let b = threads.spawn(|| call.within(Named("b"), |_| Err::<(), _>(Failure::Bad)));
        let b = b.join().unwrap();
        b.and(a)
    })
}

#[test]
fn a_parallel_blocks_own_error_survives_a_sibling_interruption() {
    let flag = Flag::new();
    let ends = Ends::default();
    let result = try_run(Control::new(&flag, &ends), Named("call"), |call| {
        blocks(call, &flag)
    });
    assert_eq!(result, Err(Failure::Bad));
    let ends = ends.0.into_inner().unwrap();
    assert_eq!(
        ends,
        [
            ("a", Ended::Interrupted(Interruption::Signal)),
            ("b", Ended::Failed),
            ("call", Ended::Failed),
        ]
    );
}

#[test]
fn an_error_that_is_the_interruption_still_interrupts_the_call() {
    let flag = Flag::new();
    let result = try_run(Control::new(&flag, &()), Named("call"), |call| {
        call.within(Named("a"), |a| {
            flag.raise(Interruption::Signal);
            a.check().map_err(Failure::from)
        })
    });
    assert_eq!(
        result,
        Ok(Outcome::Interrupted {
            reason: Interruption::Signal,
            residue: ()
        })
    );
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "propagate check()'s Err")]
fn a_swallowed_interruption_is_caught_in_debug_builds() {
    let flag = Flag::new();
    flag.raise(Interruption::Requested);
    let _ = try_run(
        Control::new(&flag, &()),
        Named("call"),
        |call: &Scope<'_, Named>| {
            let _ = call.check();
            Ok::<_, Failure>("half-built")
        },
    );
}
