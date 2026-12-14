use std::sync::Mutex;

use inflight::{hear, run, Closed, Control, Listen, Opened, Outcome, Progress, Reports};

mod common;
use common::CountsChecks;

#[derive(Clone, Copy, Debug, PartialEq)]
enum C {
    Top,
    Mid,
    Leaf,
}
impl Reports for C {
    type Event = u64;
    fn name(&self) -> &'static str {
        match self {
            C::Top => "top",
            C::Mid => "mid",
            C::Leaf => "leaf",
        }
    }
}
#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl Log {
    fn push(&self, s: String) {
        self.0.lock().unwrap().push(s);
    }
    fn count(&self, s: &str) -> usize {
        self.0.lock().unwrap().iter().filter(|x| *x == s).count()
    }
}

struct Tap<'l> {
    log: &'l Log,
    name: String,
}

impl<S: Reports + std::fmt::Debug> Listen<S> for Tap<'_>
where
    S::Event: std::fmt::Debug,
{
    fn open(&self, scope: &S) -> Opened<'_, S> {
        Opened::With(Box::new(Tap {
            log: self.log,
            name: format!("{scope:?}"),
        }))
    }
    fn event(&self, e: &S::Event) {
        self.log.push(format!("event {} {e:?}", self.name));
    }
    fn closed(&self, c: Closed) {
        self.log.push(format!("closed {} {:?}", self.name, c.ended));
    }
}

struct SameTap<'l>(&'l Log);

impl<S: Reports> Listen<S> for SameTap<'_> {
    fn event(&self, _: &S::Event) {
        self.0.push("event same".into());
    }
    fn closed(&self, _: Closed) {
        self.0.push("closed same".into());
    }
}

#[test]
fn a_same_listener_in_a_tuple_under_a_wrapper_hears_each_report_once_at_depth() {
    let log = Log::default();
    let checks = CountsChecks::default();
    let listener = Wrap((
        SameTap(&log),
        Tap {
            log: &log,
            name: "unopened".into(),
        },
    ));
    let outcome = run(Control::new(&checks, &listener), C::Top, |t| {
        t.within(C::Mid, |m| {
            m.within(C::Leaf, |l| {
                (0..3).try_for_each(|k| {
                    l.event(|| k);
                    l.check()
                })
            })
        })
    });
    assert_eq!(outcome, Outcome::Completed(()));
    assert_eq!(checks.count(), 3);
    assert_eq!(log.count("event same"), 3, "{:?}", log.0);
    assert_eq!(log.count("closed same"), 3, "{:?}", log.0);
    for name in ["Top", "Mid", "Leaf"] {
        assert_eq!(
            log.count(&format!("closed {name} Completed")),
            1,
            "{name}: {:?}",
            log.0
        );
    }
    assert_eq!(log.count("event Leaf 0"), 1, "{:?}", log.0);
}

// Passes everything on and wraps each child it hears, as a listener that thins or filters does.
struct Wrap<L>(L);

impl<S: Reports, L: Listen<S>> Listen<S> for Wrap<L> {
    fn open(&self, scope: &S) -> Opened<'_, S> {
        match hear(&self.0, scope) {
            Some(child) => Opened::With(Box::new(Wrap(child))),
            None => Opened::Skip,
        }
    }
    fn progress(&self, progress: Progress) {
        self.0.progress(progress)
    }
    fn event(&self, event: &S::Event) {
        self.0.event(event)
    }
    fn closed(&self, closed: Closed) {
        self.0.closed(closed)
    }
}
