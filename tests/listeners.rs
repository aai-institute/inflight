//! Listeners: the ready-made Timings, Collect and Rule, wrappers and runtime lists, and what a
//! panicking listener leaves behind.

use std::ops::ControlFlow;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use inflight::{
    hear, run, Closed, Collect, Control, Ended, Flag, Interrupt, Interruption, Level, Listen,
    Opened, Outcome, Progress, Reports, Rule, Timings,
};
mod common;
use common::{AsOne, CountsChecks, Named, Recorder, CALL};

#[test]
fn a_rule_hears_inside_every_scope_by_default_and_its_interruption_holds() {
    let heard = AtomicU64::new(0);
    let budget = Rule::new("budget", |_: &u64| {
        heard.fetch_add(1, Ordering::Relaxed) + 1 >= 2
    });
    let outcome = run(Control::new(&budget, &budget), CALL, |call| {
        call.within(Named("first"), |first| {
            first.event(Level::Info, || 0);
            first.check()?;
            first.event(Level::Info, || 0);
            first.check()
        })?;
        panic!("the second event interrupted the call");
        #[allow(unreachable_code)]
        Ok(())
    });
    assert_eq!(budget.interruption(), Interruption::Rule("budget"));
    assert_eq!(
        outcome,
        Outcome::Interrupted {
            reason: budget.interruption(),
            residue: ()
        }
    );
}

#[test]
fn timings_sum_each_kind_of_scope_under_its_name() {
    let timings = Timings::new();
    let _ = run(Control::new(&(), &timings), CALL, |call| {
        for _ in 0..2 {
            call.within(Named("block"), |block| {
                block.within(Named("run"), |_| Ok::<_, Interruption>(()))
            })?;
        }
        Ok(())
    });
    let totals = timings.totals();
    let names: Vec<_> = totals.keys().copied().collect();
    assert_eq!(names, ["block", "call", "run"]);
    assert!(totals["run"] <= totals["block"]);
    assert!(totals["block"] <= totals["call"]);
}

#[test]
fn collect_keeps_the_events_it_picks_from_every_scope() {
    let collect = Collect::new(|event: &u64| (event % 2 == 1).then_some(*event));
    let _ = run(Control::new(&(), &collect), CALL, |call| {
        call.event(Level::Info, || 1);
        call.within(Named("block"), |block| {
            block.event(Level::Info, || 2);
            block.event(Level::Info, || 3);
            Ok(())
        })
    });
    assert_eq!(collect.into_inner(), [1, 3]);
}

#[test]
fn an_optional_listener_hears_only_when_present() {
    for verbose in [false, true] {
        let flag = Flag::new();
        let tally = verbose.then(AsOne::default);
        let shown: &dyn Listen<Named> = tally.as_ref().map_or(&(), |t| t);
        let outcome = run(Control::new(&flag, shown), CALL, |call| {
            call.within(Named("pass"), |pass| {
                pass.check()?;
                pass.count(7, "steps").complete();
                Ok(7)
            })
        });
        assert_eq!(outcome, Outcome::Completed(7));
        assert_eq!(
            tally.map(|t| t.progress()),
            verbose.then(|| vec![(0, Some(7)), (7, Some(7))])
        );
    }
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
    fn hears(&self, level: Level) -> bool {
        self.0.hears(level)
    }
    fn event(&self, _level: Level, event: &S::Event) {
        self.0.event(_level, event)
    }
    fn closed(&self, closed: Closed) {
        self.0.closed(closed)
    }
}

#[test]
fn a_wrapped_pair_hears_each_report_once_at_depth() {
    let checks = CountsChecks::default();
    let tally = AsOne::default();
    let (recorder, outbox) = Recorder::<Named>::new();
    let listener = Wrap((&tally, &recorder));
    let outcome = run(Control::new(&checks, &listener), CALL, |call| {
        call.within(Named("mid"), |mid| {
            mid.within(Named("leaf"), |leaf| {
                (0..3).try_for_each(|k| {
                    leaf.event(Level::Info, || k);
                    leaf.check()
                })
            })
        })
    });
    assert_eq!(outcome, Outcome::Completed(()));
    assert_eq!(checks.count(), 3, "once per safe point");
    assert_eq!(
        (tally.events(), tally.closes()),
        (3, 3),
        "a listener kept for children, under a wrapper"
    );
    let record = outbox.record();
    assert_eq!(record.ended(), Some(Ended::Completed));
    let [(Named("mid"), mid)] = &record.children[..] else {
        panic!("{record:?}")
    };
    assert_eq!(mid.ended(), Some(Ended::Completed));
    let [(Named("leaf"), leaf)] = &mid.children[..] else {
        panic!("{mid:?}")
    };
    assert_eq!(leaf.ended(), Some(Ended::Completed));
    assert_eq!(leaf.events, [0, 1, 2]);
}

// A runtime-sized list, e.g. listeners a user registered.
struct Many<'a, S: Reports>(Vec<Box<dyn Listen<S> + 'a>>);

impl<S: Reports> Listen<S> for Many<'_, S> {
    fn open(&self, scope: &S) -> Opened<'_, S> {
        let heard: Vec<_> = self.0.iter().filter_map(|l| hear(&**l, scope)).collect();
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

#[test]
fn runtime_lists_ask_each_rule_once_and_tell_each_listener_once() {
    let (a, b) = (CountsChecks::default(), CountsChecks::default());
    let (x, y) = (AsOne::default(), AsOne::default());
    let rules = Rules(vec![Box::new(&a), Box::new(&b)]);
    let many = Many(vec![Box::new(&x), Box::new(Wrap(&y))]);
    let _ = run(Control::new(&rules, &many), CALL, |call| {
        call.within(Named("p"), |p| p.within(Named("q"), |q| q.check()))
    });
    drop((rules, many));
    assert_eq!((a.count(), b.count()), (1, 1));
    assert_eq!((x.closes(), y.closes()), (3, 3));
}

// A usual test listener: a log behind a Mutex, unwrapped.
#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl Listen<Named> for Log {
    fn hears(&self, _level: Level) -> bool {
        true
    }
    fn event(&self, _level: Level, event: &u64) {
        let mut log = self.0.lock().unwrap();
        log.push(format!("event {event}"));
        assert!(*event < 3, "listener bug");
    }
    fn closed(&self, closed: Closed) {
        self.0
            .lock()
            .unwrap()
            .push(format!("closed {:?}", closed.ended));
    }
}

#[test]
fn a_listener_panic_under_its_lock_is_a_panic_not_an_abort() {
    let log = Log::default();
    let caught = catch_unwind(AssertUnwindSafe(|| {
        run(Control::new(&(), &log), CALL, |call| {
            call.within(Named("part"), |part| {
                for k in 0..5 {
                    part.event(Level::Info, || k);
                }
                Ok::<_, Interruption>(())
            })
        })
    }));
    assert!(caught.is_err());
}

struct PanicsAtTwo(AtomicU64);

impl Listen<Named> for PanicsAtTwo {
    fn progress(&self, progress: Progress) {
        if progress.done == 2 {
            panic!("listener bug at 2");
        }
        self.0.store(progress.done, Ordering::Relaxed);
    }
}

#[test]
fn a_progress_panic_keeps_the_count() {
    let counts = PanicsAtTwo(AtomicU64::new(0));
    let _ = run(Control::new(&(), &counts), CALL, |call| {
        let steps = call.count(None, "steps");
        steps.advance(1);
        let _ = catch_unwind(AssertUnwindSafe(|| steps.advance(1)));
        steps.advance(1);
        Ok(())
    });
    assert_eq!(counts.0.load(Ordering::Relaxed), 3);
}

// Panics as it hears a count's rest, and as it drops; counts its closes.
struct PanicsAtTheEnd<'a>(&'a AtomicU64);

impl Listen<Named> for PanicsAtTheEnd<'_> {
    fn open(&self, _: &Named) -> Opened<'_, Named> {
        Opened::With(Box::new(PanicsAtTheEnd(self.0)))
    }
    fn progress(&self, progress: Progress) {
        assert_eq!(progress.done, 0, "listener bug in the last report");
    }
    fn closed(&self, _: Closed) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for PanicsAtTheEnd<'_> {
    fn drop(&mut self) {
        assert_eq!(self.0.load(Ordering::Relaxed), 0, "listener bug in drop");
    }
}

#[test]
fn a_listener_that_panics_at_a_scope_s_end_hears_it_close_and_aborts_nothing() {
    let closes = AtomicU64::new(0);
    let listener = std::mem::ManuallyDrop::new(PanicsAtTheEnd(&closes));
    let caught = catch_unwind(AssertUnwindSafe(|| {
        run(
            Control::listening(&*listener),
            CALL,
            |call| -> Result<(), _> {
                // Long enough that its last units are heard as the scope ends.
                call.count(1 << 20, "steps").advance(1);
                panic!("the algorithm's")
            },
        )
    }));
    assert_eq!(
        *caught.unwrap_err().downcast::<&str>().unwrap(),
        "the algorithm's"
    );
    assert_eq!(closes.load(Ordering::Relaxed), 1);
}

// Counts its closes, and panics on the first that completed.
#[derive(Default)]
struct PanicsOnClose(AtomicU64);

impl Listen<Named> for PanicsOnClose {
    fn closed(&self, closed: Closed) {
        self.0.fetch_add(1, Ordering::Relaxed);
        if closed.ended == Ended::Completed {
            panic!("listener bug in closed");
        }
    }
}

#[test]
fn a_closed_panic_closes_each_scope_once() {
    let seen = PanicsOnClose::default();
    let caught = catch_unwind(AssertUnwindSafe(|| {
        run(Control::new(&(), &seen), CALL, |call| {
            call.within(Named("part"), |_| Ok::<_, Interruption>(()))
        })
    }));
    assert!(caught.is_err());
    assert_eq!(seen.0.load(Ordering::Relaxed), 2);
}

#[test]
fn a_recorder_beside_a_panicking_closed_still_hears_the_close() {
    let (recorder, outbox) = Recorder::<Named>::new();
    let both = (PanicsOnClose::default(), recorder);
    let _ = catch_unwind(AssertUnwindSafe(|| {
        run(Control::new(&(), &both), CALL, |call| {
            call.within(Named("part"), |_| Ok::<_, Interruption>(()))
        })
    }));
    let record = outbox.record();
    assert!(record.closed.is_some());
    assert_eq!(record.children.len(), 1);
    assert!(record.children[0].1.closed.is_some(), "{record:?}");
}

struct PanicsOnOpen;

impl Listen<Named> for PanicsOnOpen {
    fn open(&self, scope: &Named) -> Opened<'_, Named> {
        if scope.0 == "block" {
            panic!("open")
        }
        Opened::Same
    }
}

#[test]
fn a_pair_whose_second_panics_in_open_leaves_no_open_scope_recorded() {
    let (recorder, outbox) = Recorder::<Named>::new();
    let pair = (&recorder, PanicsOnOpen);
    let caught = catch_unwind(AssertUnwindSafe(|| {
        run(Control::new(&(), &pair), CALL, |call| {
            call.within(Named("block"), |_| Ok::<_, Interruption>(()))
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

// A listener whose progress waits on rayon, which may run a task of the call it hears.
#[cfg(feature = "rayon")]
struct Yields(std::sync::Arc<Mutex<Vec<u64>>>);

#[cfg(feature = "rayon")]
impl Listen<Named> for Yields {
    fn progress(&self, progress: Progress) {
        self.0.lock().unwrap().push(progress.done);
        rayon::yield_now();
    }
}

#[cfg(feature = "rayon")]
#[test]
fn a_progress_that_uses_rayon_finishes_and_hears_every_count_once() {
    let heard = std::sync::Arc::default();
    common::count_a_step_inside_a_callback(Yields(std::sync::Arc::clone(&heard)));
    assert_eq!(*heard.lock().unwrap(), [0, 1, 2]);
}

// A listener that panics at the first step, once a second one was counted while it ran.
struct PanicsAtTheFirstStep {
    heard: Mutex<Vec<u64>>,
    turns: std::sync::Barrier,
}

impl Listen<Named> for PanicsAtTheFirstStep {
    fn progress(&self, progress: Progress) {
        self.heard.lock().unwrap().push(progress.done);
        if progress.done == 1 {
            self.turns.wait();
            self.turns.wait();
            panic!("the listener fails");
        }
    }
}

#[test]
fn a_count_left_to_a_progress_that_panics_is_heard() {
    let listener = PanicsAtTheFirstStep {
        heard: Mutex::default(),
        turns: std::sync::Barrier::new(2),
    };
    let _ = inflight::run(Control::listening(&listener), CALL, |call| {
        let steps = call.count(2, "steps");
        std::thread::scope(|threads| {
            let first = threads.spawn(|| steps.advance(1));
            listener.turns.wait();
            steps.advance(1);
            listener.turns.wait();
            assert!(first.join().is_err(), "the panic reaches its reporter");
        });
        Ok::<_, Interruption>(())
    });
    assert_eq!(*listener.heard.lock().unwrap(), [0, 1, 2]);
}
