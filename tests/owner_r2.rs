use std::ops::ControlFlow;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use inflight::{
    run, Control, Flag, Interrupt, Interruption, Listen, Opened, Outcome, Progress, Reports,
};
mod common;
use common::Standard;

// A solver's own vocabulary: each step reports its residual.
#[derive(Clone, Debug)]
struct Solve;
#[derive(Debug)]
enum SolveEvent {
    Step { residual: f64 },
}
impl Reports for Solve {
    type Event = SolveEvent;
    fn name(&self) -> &'static str {
        "solve"
    }
}
impl Standard for SolveEvent {
    fn is_iteration(&self) -> bool {
        matches!(self, SolveEvent::Step { .. })
    }
    fn residual(&self) -> Option<f64> {
        match self {
            SolveEvent::Step { residual } => Some(*residual),
        }
    }
}

// Generic ETA bar: needs only Progress and time; no Standard.
struct Eta(Mutex<Option<(Instant, String)>>);
impl<S: Reports> Listen<S> for Eta {
    fn progress(&self, p: Progress) {
        let mut g = self.0.lock().unwrap();
        let start = g.get_or_insert((Instant::now(), String::new())).0;
        if let Some(total) = p.total.filter(|_| p.done > 0) {
            let left = start
                .elapsed()
                .mul_f64((total - p.done) as f64 / p.done as f64);
            g.as_mut().unwrap().1 = format!("{}/{} eta {:?}", p.done, total, left);
        }
    }
}

// Generic max wall time per iteration, per scope: Iteration alone suffices. A listener cannot
// interrupt, so it raises its flag, which interrupts at the next safe point.
struct PerIteration {
    budget: Duration,
    flag: Flag,
}
impl Interrupt for PerIteration {
    fn check(&self) -> ControlFlow<Interruption> {
        self.flag.check()
    }
}
impl<S: Reports> Listen<S> for PerIteration
where
    S::Event: Standard,
{
    fn open(&self, _: &S) -> Opened<'_, S> {
        Opened::With(Box::new(PerIterationIn {
            rule: self,
            last: Mutex::new(Instant::now()),
        }))
    }
}
struct PerIterationIn<'r> {
    rule: &'r PerIteration,
    last: Mutex<Instant>,
}
impl<S: Reports> Listen<S> for PerIterationIn<'_>
where
    S::Event: Standard,
{
    fn open(&self, scope: &S) -> Opened<'_, S> {
        Listen::<S>::open(self.rule, scope)
    }
    fn event(&self, e: &S::Event) {
        if e.is_iteration() {
            let mut last = self.last.lock().unwrap();
            if last.elapsed() > self.rule.budget {
                self.rule.flag.raise(Interruption::Deadline);
            }
            *last = Instant::now();
        }
    }
}

#[test]
fn eta_and_per_iteration_need_no_payload() {
    let eta = Eta(Mutex::new(None));
    let per = PerIteration {
        budget: Duration::from_millis(5),
        flag: Flag::new(),
    };
    let out = run(Control::new(&per, &(&eta, &per)), Solve, |call| {
        call.within(Solve, |s| {
            for k in 0..10u64 {
                if k == 3 {
                    std::thread::sleep(Duration::from_millis(10));
                }
                s.check()?;
                s.event(|| SolveEvent::Step { residual: 1.0 });
                s.progress(k + 1, Some(10));
            }
            Ok(())
        })
    });
    assert_eq!(
        out,
        Outcome::Interrupted {
            reason: Interruption::Deadline,
            residue: ()
        }
    );
    // The slow iteration's event raises the flag; the next check interrupts.
    assert!(eta
        .0
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .1
        .starts_with("4/10"));
}

// Generic stagnation: interrupt once `patience` residuals in a row did not beat the best by
// `factor`, judged per scope.
struct Stagnation {
    patience: u32,
    factor: f64,
    flag: Flag,
}
impl Interrupt for Stagnation {
    fn check(&self) -> ControlFlow<Interruption> {
        self.flag.check()
    }
}
impl<S: Reports> Listen<S> for Stagnation
where
    S::Event: Standard,
{
    fn open(&self, _: &S) -> Opened<'_, S> {
        Opened::With(Box::new(StagnationIn {
            rule: self,
            state: Mutex::new((f64::INFINITY, 0)),
        }))
    }
}
struct StagnationIn<'r> {
    rule: &'r Stagnation,
    state: Mutex<(f64, u32)>,
}
impl<S: Reports> Listen<S> for StagnationIn<'_>
where
    S::Event: Standard,
{
    fn open(&self, scope: &S) -> Opened<'_, S> {
        Listen::<S>::open(self.rule, scope)
    }
    fn event(&self, e: &S::Event) {
        if let Some(r) = e.residual() {
            let mut s = self.state.lock().unwrap();
            *s = match r < s.0 * self.rule.factor {
                true => (r, 0),
                false => (s.0, s.1 + 1),
            };
            if s.1 >= self.rule.patience {
                self.rule.flag.raise(Interruption::Requested);
            }
        }
    }
}

#[test]
fn a_residual_rule_interrupts_at_the_next_check() {
    let stall = Stagnation {
        patience: 3,
        factor: 0.9,
        flag: Flag::new(),
    };
    let mut steps = 0;
    let out = run(Control::new(&stall, &stall), Solve, |call| {
        call.within(Solve, |s| -> Result<(), Interruption> {
            loop {
                s.check()?;
                steps += 1;
                let residual = if steps < 5 { 1.0 / steps as f64 } else { 0.2 };
                s.event(|| SolveEvent::Step { residual });
            }
        })
    });
    assert_eq!(
        out,
        Outcome::Interrupted {
            reason: Interruption::Requested,
            residue: ()
        }
    );
    assert_eq!(steps, 8);
}
