use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use inflight::{run, Closed, Control, Interrupt, Interruption, Listen, Opened, Progress, Reports};

// A library owner's time-based Every: pass on progress at most once per `period`, per scope.
struct Throttle<L> {
    period: Duration,
    inner: L,
    last: Mutex<Option<Instant>>,
}

impl<S: Reports, L: Listen<S>> Listen<S> for Throttle<L> {
    fn open(&self, scope: &S) -> Opened<'_, S> {
        // Must wrap whatever `inner` decided; Opened cannot be inspected.
        match inflight::hear(&self.inner, scope) {
            None => Opened::Skip,
            Some(inner) => Opened::With(Box::new(Throttle {
                period: self.period,
                inner,
                last: Mutex::new(None),
            })),
        }
    }
    fn progress(&self, progress: Progress) {
        let mut last = self.last.lock().unwrap();
        if last.is_none_or(|t| t.elapsed() >= self.period) {
            *last = Some(Instant::now());
            self.inner.progress(progress);
        }
    }
    fn closed(&self, closed: Closed) {
        self.inner.closed(closed)
    }
}

// A runtime-sized list, e.g. listeners a user registered.
struct Many<'a, S: Reports>(Vec<Box<dyn Listen<S> + 'a>>);

impl<S: Reports> Listen<S> for Many<'_, S> {
    fn open(&self, scope: &S) -> Opened<'_, S> {
        let heard: Vec<_> = self
            .0
            .iter()
            .filter_map(|l| inflight::hear(&**l, scope))
            .collect();
        match heard.is_empty() {
            true => Opened::Skip,
            false => Opened::With(Box::new(Many(heard))),
        }
    }
    fn progress(&self, progress: Progress) {
        self.0.iter().for_each(|l| l.progress(progress))
    }
    fn closed(&self, closed: Closed) {
        self.0.iter().for_each(|l| l.closed(closed))
    }
}

// A runtime-sized list of rules, each asked in turn.
struct Rules<'a>(Vec<Box<dyn Interrupt + 'a>>);

impl Interrupt for Rules<'_> {
    fn check(&self) -> ControlFlow<Interruption> {
        self.0.iter().try_for_each(|r| r.check())
    }
}

#[derive(Clone, Debug)]
struct Named;
impl Reports for Named {
    type Event = ();
    fn name(&self) -> &'static str {
        "named"
    }
}

#[derive(Default)]
struct Counting(AtomicU64);
impl Interrupt for Counting {
    fn check(&self) -> ControlFlow<Interruption> {
        self.0.fetch_add(1, Relaxed);
        ControlFlow::Continue(())
    }
}

#[derive(Default)]
struct Closes(AtomicU64);
impl<S: Reports> Listen<S> for Closes {
    fn closed(&self, _: Closed) {
        self.0.fetch_add(1, Relaxed);
    }
}

#[test]
fn a_wrapped_listener_hears_every_scope_and_the_rule_is_asked_once_per_safe_point() {
    let rule = Counting::default();
    let closes = Closes::default();
    let t = Throttle {
        period: Duration::ZERO,
        inner: &closes,
        last: Mutex::new(None),
    };
    let _ = run(Control::new(&rule, &t), Named, |call| {
        call.within(Named, |a| a.within(Named, |b| b.check()))
    });
    assert_eq!(rule.0.into_inner(), 1, "one safe point");
    assert_eq!(closes.0.into_inner(), 3, "the root and two scopes");
}

#[test]
fn runtime_lists_ask_each_rule_once_and_tell_each_listener_once() {
    let (a, b) = (Counting::default(), Counting::default());
    let (x, y) = (Closes::default(), Closes::default());
    let rules = Rules(vec![Box::new(&a), Box::new(&b)]);
    let many = Many(vec![
        Box::new(&x),
        Box::new(Throttle {
            period: Duration::ZERO,
            inner: &y,
            last: Mutex::new(None),
        }),
    ]);
    let _ = run(Control::new(&rules, &many), Named, |call| {
        call.within(Named, |p| p.within(Named, |q| q.check()))
    });
    drop((rules, many));
    assert_eq!((a.0.into_inner(), b.0.into_inner()), (1, 1));
    assert_eq!((x.0.into_inner(), y.0.into_inner()), (3, 3));
}
