use std::sync::Mutex;

use inflight::{run, Closed, Control, Flag, Interruption, Listen, Opened, Outcome, Reports, Scope};

mod common;
use common::CountsChecks;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Out(&'static str);
impl Reports for Out {
    type Event = ();
    fn name(&self) -> &'static str {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct In(&'static str);
impl Reports for In {
    type Event = ();
    fn name(&self) -> &'static str {
        self.0
    }
}

impl inflight::Within<In> for Out {
    fn scope(inner: &In) -> Self {
        Out(inner.0)
    }
    fn event(_: &()) -> Option<()> {
        Some(())
    }
}

#[derive(Default)]
struct Log(Mutex<Vec<String>>);
struct Named<'l>(&'l Log, &'static str);

impl Listen<Out> for Log {
    fn open(&self, scope: &Out) -> Opened<'_, Out> {
        self.0.lock().unwrap().push(format!("open {}", scope.0));
        Opened::With(Box::new(Named(self, scope.0)))
    }
}
impl Listen<Out> for Named<'_> {
    fn open(&self, scope: &Out) -> Opened<'_, Out> {
        self.0.open(scope)
    }
    fn closed(&self, closed: Closed) {
        let line = format!("close {} {:?}", self.1, closed.ended);
        self.0 .0.lock().unwrap().push(line);
    }
}

fn inner(control: Control<'_, In>, name: &'static str) -> Outcome<()> {
    run(control, In(name), |call| {
        call.within(In("work"), |w| w.check())
    })
}

// approx-chol's `factorize_complement` shape: the nest is let-bound and outlives the inner call.
#[test]
fn a_let_bound_nest_closes_before_its_sibling_opens() {
    let log = Log::default();
    run(Control::new(&(), &log), Out("call"), |call| {
        let _ = call.nest(|reducing| inner(reducing, "reducing").into_result());
        call.within(Out("factoring"), |_| Ok::<_, Interruption>(()))
    });
    let log = log.0.into_inner().unwrap();
    let close = log
        .iter()
        .position(|l| l.starts_with("close reducing"))
        .unwrap();
    let open = log.iter().position(|l| l == "open factoring").unwrap();
    assert!(close < open, "{log:#?}");
}

#[test]
fn a_reused_nest_opens_a_scope_per_inner_call_each_ending_as_it_ended() {
    let log = Log::default();
    let stop = Flag::new();
    let outcome = run(Control::new(&stop, &log), Out("call"), |call| {
        call.nest(|nest| {
            inner(nest, "phase").into_result()?;
            stop.raise(Interruption::Requested);
            let second = inner(nest, "phase");
            assert!(matches!(second, Outcome::Interrupted { .. }));
            second.into_result()
        })
    });
    assert!(matches!(outcome, Outcome::Interrupted { .. }));
    let log = log.0.into_inner().unwrap();
    let phases: Vec<_> = log
        .iter()
        .filter(|l| l.starts_with("close phase"))
        .collect();
    assert_eq!(
        phases,
        [
            "close phase Completed",
            "close phase Interrupted(Requested)"
        ],
        "{log:#?}"
    );
}

#[test]
fn parallel_inner_safe_points_ask_the_outer_check_once_each() {
    let checks = CountsChecks::default();
    run(Control::new(&checks, &()), Out("call"), |call| {
        let _ = call.nest(|nest| {
            run(nest, In("phase"), |inner: &Scope<'_, In>| {
                std::thread::scope(|t| {
                    for _ in 0..4 {
                        t.spawn(|| inner.within(In("block"), |b| b.check()));
                    }
                });
                Ok(())
            })
            .into_result()
        });
        Ok(())
    });
    assert_eq!(checks.count(), 4);
}
