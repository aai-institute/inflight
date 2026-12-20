use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Duration;

use inflight::{
    hear, run, try_run, Closed, Collect, Control, ControlRef, Deadline, Flag, Interrupt,
    Interrupting, Interruption, Level, Listen, Opened, Outcome, Progress, Reports, Rule, Timings,
    Within,
};
mod common;
use common::{Recorded, Recorder};

// ---- instrumenting: vocabulary

#[derive(Clone, Debug, PartialEq)]
pub enum SolveScope {
    Solve,
    Sweep { block: usize },
    Smoothing(SmoothScope),
}

#[derive(Clone, Debug, PartialEq)]
pub enum SolveEvent {
    Step { residual: f64 },
    Smoothing(SmoothEvent),
}

impl Reports for SolveScope {
    type Event = SolveEvent;
    fn name(&self) -> &'static str {
        match self {
            Self::Solve => "solve",
            Self::Sweep { .. } => "sweep",
            Self::Smoothing(inner) => inner.name(),
        }
    }
}

// ---- instrumenting: errors

#[derive(Debug, PartialEq)]
pub enum SolveError {
    Singular { block: usize },
    Interrupted(Interruption),
}

impl From<Interruption> for SolveError {
    fn from(reason: Interruption) -> Self {
        Self::Interrupted(reason)
    }
}

impl Interrupting for SolveError {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Self::Interrupted(reason) => Some(*reason),
            Self::Singular { .. } => None,
        }
    }
}

// ---- instrumenting: a third-party inner algorithm

#[derive(Clone, Debug, PartialEq)]
pub enum SmoothScope {
    Pass,
}
#[derive(Clone, Debug, PartialEq)]
pub enum SmoothEvent {
    Swept,
}
impl Reports for SmoothScope {
    type Event = SmoothEvent;
    fn name(&self) -> &'static str {
        "smoothing pass"
    }
}

pub fn smooth(x: &mut [f64], control: ControlRef<'_, SmoothScope>) -> Outcome<()> {
    run(control, SmoothScope::Pass, |pass| {
        for v in x.iter_mut() {
            *v *= 0.5;
        }
        pass.event(Level::Info, || SmoothEvent::Swept);
        pass.check()
    })
}

impl Within<SmoothScope> for SolveScope {
    fn scope(inner: &SmoothScope) -> Self {
        Self::Smoothing(inner.clone())
    }
    fn event(inner: &SmoothEvent) -> Option<SolveEvent> {
        Some(SolveEvent::Smoothing(inner.clone()))
    }
}

// ---- instrumenting: the entry point

pub fn solve<'c>(
    blocks: &mut [Vec<f64>],
    control: impl Into<ControlRef<'c, SolveScope>>,
) -> Result<Outcome<f64>, SolveError> {
    try_run(control, SolveScope::Solve, |call| {
        let sweeps = call.count(blocks.len(), "blocks");
        let mut worst = 0.0_f64;
        for (block, x) in blocks.iter_mut().enumerate() {
            if x.is_empty() {
                return Err(SolveError::Singular { block });
            }
            let residual = sweeps.within(SolveScope::Sweep { block }, |sweep| {
                let steps = sweep.count(10, "steps");
                let mut residual = 1.0;
                for _ in 0..10 {
                    residual /= 2.0;
                    steps.advance(1);
                    sweep.info(|| SolveEvent::Step { residual });
                    sweep.check()?;
                }
                Ok::<_, SolveError>(residual)
            })?;
            call.nest(|control| smooth(x, control).into_result())?;
            worst = worst.max(residual);
        }
        Ok(worst)
    })
}

// ---- instrumenting: parallel blocks

pub fn solve_parallel(blocks: &mut [Vec<f64>], control: ControlRef<'_, SolveScope>) -> Outcome<()> {
    let total = blocks.len() as u64;
    run(control, SolveScope::Solve, |call| {
        std::thread::scope(|threads| {
            let handles: Vec<_> = blocks
                .iter_mut()
                .enumerate()
                .map(|(block, x)| {
                    threads.spawn(move || {
                        call.within(SolveScope::Sweep { block }, |sweep| {
                            x.iter_mut().for_each(|v| *v *= 0.5);
                            sweep.check()
                        })?;
                        call.advance(1, Some(total));
                        Ok(())
                    })
                })
                .collect();
            handles.into_iter().try_for_each(|h| h.join().unwrap())
        })
    })
}

// ---- instrumenting: residue

#[derive(Debug, PartialEq)]
pub struct Iterate {
    pub x: f64,
    pub k: u64,
}

pub fn iterate<'c>(
    mut state: Iterate,
    control: impl Into<ControlRef<'c, SolveScope>>,
) -> Outcome<Iterate, Iterate> {
    run(control, SolveScope::Solve, |call| {
        while state.k < 100 {
            state.x /= 2.0;
            state.k += 1;
            let residual = state.x;
            call.info(|| SolveEvent::Step { residual });
            call.check()?;
        }
        Ok(())
    })
    .holding(state)
}

// ---- instrumenting: check-only library

#[derive(Clone, Debug)]
pub struct Counting;

impl Reports for Counting {
    type Event = std::convert::Infallible;
    fn name(&self) -> &'static str {
        "counting"
    }
}

pub fn count_to(n: u64, control: ControlRef<'_, Counting>) -> Outcome<u64> {
    run(control, Counting, |call| {
        for i in 0..n {
            call.progress(i, Some(n));
            call.check()?;
        }
        Ok(n)
    })
}

// ---- observing: a rule

pub fn fill_cap(seen: &AtomicU64, budget: u64) -> Rule<impl Fn(&SolveEvent) -> bool + Sync + '_> {
    Rule::new("fill cap", move |event: &SolveEvent| {
        matches!(event, SolveEvent::Step { .. }) && seen.fetch_add(1, Relaxed) >= budget
    })
}

// ---- observing: a rule per scope

pub struct Stagnation {
    patience: u32,
    flag: Flag,
}

impl Stagnation {
    pub const INTERRUPTION: Interruption = Interruption::Rule("stagnation");

    pub fn new(patience: u32) -> Self {
        Self {
            patience,
            flag: Flag::new(),
        }
    }
}

impl Interrupt for Stagnation {
    fn check(&self) -> std::ops::ControlFlow<Interruption> {
        self.flag.check()
    }
}

impl Listen<SolveScope> for Stagnation {
    // Each scope converges on its own, so each gets a fresh count.
    fn open(&self, _scope: &SolveScope) -> Opened<'_, SolveScope> {
        Opened::With(Box::new(Patience {
            rule: self,
            best: Mutex::new((f64::INFINITY, 0)),
        }))
    }
}

struct Patience<'r> {
    rule: &'r Stagnation,
    best: Mutex<(f64, u32)>,
}

impl Listen<SolveScope> for Patience<'_> {
    fn open(&self, scope: &SolveScope) -> Opened<'_, SolveScope> {
        self.rule.open(scope)
    }
    fn event(&self, _level: Level, event: &SolveEvent) {
        if let SolveEvent::Step { residual } = *event {
            let mut best = self.best.lock().unwrap();
            *best = match residual < best.0 {
                true => (residual, 0),
                false => (best.0, best.1 + 1),
            };
            if best.1 >= self.rule.patience {
                self.rule.flag.raise(Stagnation::INTERRUPTION);
            }
        }
    }
}

// ---- observing: a listener

#[derive(Default)]
pub struct Closes(AtomicU64);

impl<S: Reports> Listen<S> for Closes {
    fn closed(&self, _closed: Closed) {
        self.0.fetch_add(1, Relaxed);
    }
}

// ---- observing: state per scope

pub struct SweepTimer {
    slow: AtomicU64,
}

struct OneSweep<'t> {
    timer: &'t SweepTimer,
}

impl Listen<SolveScope> for SweepTimer {
    fn open(&self, scope: &SolveScope) -> Opened<'_, SolveScope> {
        match scope {
            SolveScope::Solve => Opened::Same,
            SolveScope::Sweep { .. } => Opened::With(Box::new(OneSweep { timer: self })),
            SolveScope::Smoothing(_) => Opened::Skip,
        }
    }
}

impl Listen<SolveScope> for OneSweep<'_> {
    fn closed(&self, closed: Closed) {
        if closed.elapsed > Duration::from_millis(100) {
            self.timer.slow.fetch_add(1, Relaxed);
        }
    }
}

// ---- observing: a wrapper of the owner's own

pub struct Quiet<L>(pub L);

impl<S: Reports, L: Listen<S>> Listen<S> for Quiet<L> {
    fn open(&self, scope: &S) -> Opened<'_, S> {
        match hear(&self.0, scope) {
            Some(child) => Opened::With(Box::new(Quiet(child))),
            None => Opened::Skip,
        }
    }
    fn closed(&self, closed: Closed) {
        self.0.closed(closed)
    }
}

// ---- tests that run the examples

#[test]
fn solve_under_a_flag_and_a_deadline() {
    let cancel = Flag::new();
    let mut blocks = vec![vec![1.0; 4]; 3];
    let control = Control::new()
        .interruptible_by(&cancel)
        .interruptible_by(Deadline::after(Duration::from_secs(30)));
    let outcome = solve(&mut blocks, &control);
    assert!(matches!(outcome, Ok(Outcome::Completed(_))));
}

#[test]
fn a_rule_interruption_is_named() {
    let seen = AtomicU64::new(0);
    let cap = fill_cap(&seen, 3);
    let mut blocks = vec![vec![1.0; 4]; 3];
    match solve(
        &mut blocks,
        &Control::new().interruptible_by(&cap).observed_by(&cap),
    ) {
        Ok(Outcome::Interrupted { reason, .. }) if reason == cap.interruption() => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(cap.interruption(), Interruption::Rule("fill cap"));
}

#[test]
fn an_own_error_wins() {
    let mut blocks = vec![vec![1.0; 4], vec![]];
    assert_eq!(
        solve(&mut blocks, ControlRef::default()),
        Err(SolveError::Singular { block: 1 })
    );
}

#[test]
fn rules_and_listeners_compose() {
    let closes = Closes::default();
    let seen = AtomicU64::new(0);
    let cap = fill_cap(&seen, 1000);
    let stagnation = Stagnation::new(5);
    let mut blocks = vec![vec![1.0; 4]; 2];
    let outcome = solve(
        &mut blocks,
        ControlRef::new(&(&cap, &stagnation), &(&cap, (&stagnation, &closes))),
    )
    .unwrap();
    assert!(matches!(outcome, Outcome::Completed(_)));
    assert!(closes.0.load(Relaxed) > 0);
}

#[test]
fn a_rule_per_scope_interrupts_the_call() {
    let stagnation = Stagnation::new(0);
    let mut blocks = vec![vec![1.0; 4]; 2];
    let control = Control::new()
        .interruptible_by(&stagnation)
        .observed_by(&stagnation);
    let outcome = solve(&mut blocks, &control);
    assert_eq!(
        outcome,
        Ok(Outcome::Interrupted {
            reason: Stagnation::INTERRUPTION,
            residue: ()
        })
    );
}

#[test]
fn an_optional_listener() {
    let bar: Option<Closes> = None;
    let shown: &dyn Listen<SolveScope> = bar.as_ref().map_or(&(), |b| b);
    let mut blocks = vec![vec![1.0; 4]; 2];
    assert!(solve(&mut blocks, ControlRef::new(&Flag::new(), shown)).is_ok());
}

#[test]
fn state_per_scope_and_a_wrapper() {
    let timer = SweepTimer {
        slow: AtomicU64::new(0),
    };
    let mut blocks = vec![vec![1.0; 4]; 2];
    assert!(solve(&mut blocks, ControlRef::new(&(), &Quiet(&timer))).is_ok());
    assert_eq!(timer.slow.load(Relaxed), 0);
}

#[test]
fn timings_sum_each_name() {
    let timings = Timings::new();
    let mut blocks = vec![vec![1.0; 4]; 2];
    assert!(solve(&mut blocks, &Control::new().observed_by(&timings)).is_ok());
    let names: Vec<_> = timings.totals().into_keys().collect();
    assert_eq!(names, ["smoothing pass", "solve", "sweep"]);
}

#[test]
fn collect_keeps_what_it_picks() {
    let residuals = Collect::new(|event: &SolveEvent| match event {
        SolveEvent::Step { residual } => Some(*residual),
        SolveEvent::Smoothing(_) => None,
    });
    let mut blocks = vec![vec![1.0; 4]; 2];
    assert!(solve(&mut blocks, &Control::new().observed_by(&residuals)).is_ok());
    assert_eq!(residuals.into_inner().len(), 20);
}

#[test]
fn a_nested_call_joins_the_tree() {
    let (forward, outbox) = Recorder::<SolveScope>::new();
    let mut blocks = vec![vec![1.0; 4]; 1];
    assert!(solve(&mut blocks, ControlRef::new(&(), &forward)).is_ok());
    let record: Recorded<SolveScope> = outbox.record();
    let scopes: Vec<_> = record.children.iter().map(|(scope, _)| scope).collect();
    assert_eq!(
        scopes,
        [
            &SolveScope::Sweep { block: 0 },
            &SolveScope::Smoothing(SmoothScope::Pass)
        ]
    );
    assert_eq!(
        record.children[1].1.events,
        [SolveEvent::Smoothing(SmoothEvent::Swept)]
    );
}

#[test]
fn parallel_blocks_report_ordered_progress() {
    let (forward, outbox) = Recorder::<SolveScope>::new();
    let mut blocks = vec![vec![1.0; 4]; 8];
    assert_eq!(
        solve_parallel(&mut blocks, ControlRef::new(&(), &forward)),
        Outcome::Completed(())
    );
    let record: Recorded<SolveScope> = outbox.record();
    assert_eq!(
        record.progress,
        Some(Progress {
            done: 8,
            total: Some(8)
        })
    );
    assert_eq!(record.children.len(), 8);
}

#[test]
fn an_interrupted_iteration_resumes_from_its_residue() {
    let seen = AtomicU64::new(0);
    let cap = fill_cap(&seen, 9);
    let Outcome::Interrupted { residue, .. } =
        iterate(Iterate { x: 1.0, k: 0 }, ControlRef::new(&cap, &cap))
    else {
        panic!("the cap interrupts it");
    };
    assert_eq!(residue.k, 10);
    assert!(matches!(
        iterate(residue, ControlRef::default()),
        Outcome::Completed(Iterate { k: 100, .. })
    ));
}

#[test]
fn a_check_only_library_takes_any_interruption() {
    assert_eq!(
        count_to(5, ControlRef::new(&Flag::new(), &())),
        Outcome::Completed(5)
    );
}
