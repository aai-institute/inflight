# Interrupt a call

This guide ends an instrumented call from outside: on a signal, after a time, or by a rule on what the call reports. The first half of its [`Control`](crate::Control) takes the tokens, the second the listeners:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
# use inflight::{Collect, Control, Deadline, Flag, Timings};
# use std::time::Duration;
# let mut blocks = vec![vec![1.0; 4]; 2];
# let (cancel, deadline) = (Flag::new(), Deadline::after(Duration::from_secs(3600)));
# let (bar, log) = (Timings::new(), Collect::new(|event: &SolveEvent| Some(event.clone())));
# let outcome =
solve(&mut blocks, Control::new(&(&cancel, deadline), &(&bar, &log)))
# ;
# assert!(outcome.is_ok());
```

Pair tokens to use several: `(a, b)` interrupts when either does. [`Flag`](crate::Flag) and [`Deadline`](crate::Deadline) are ready-made; a token of your own implements [`Interrupt`](crate::Interrupt), one method.

## By a rule on what it reports

A [`Rule`](crate::Rule) listens, decides, and interrupts at the next safe point. Pass it as both halves:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Control, Rule};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

# let mut blocks = vec![vec![1.0; 4]; 2];
# let budget = 3;
let seen = AtomicU64::new(0);
let cap = Rule::new("fill cap", |event: &SolveEvent| {
    matches!(event, SolveEvent::Step { .. }) && seen.fetch_add(1, Relaxed) >= budget
});
match solve(&mut blocks, Control::new(&cap, &cap)) {
    Err(SolveError::Interrupted(reason)) if reason == cap.interruption() => {
        println!("out of budget");
    }
    other => {
        println!("{other:?}");
#       panic!("the cap interrupts it");
    }
}
```

It interrupts with `Interruption::Rule(name)`, so you can tell it from a cancel.

## By a rule that keeps state per scope

Hand each scope a fresh child in [`open`](crate::Listen::open), and let the children raise one [`Flag`](crate::Flag); one scope's verdict interrupts the whole call:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Flag, Interrupt, Interruption, Level, Listen, Opened};
use std::ops::ControlFlow;
use std::sync::Mutex;

pub struct Stagnation {
    patience: u32,
    flag: Flag,
}

struct Patience<'r> {
    rule: &'r Stagnation,
    best: Mutex<(f64, u32)>,                       // the best residual, and the steps since it
}

impl Stagnation {
    pub const INTERRUPTION: Interruption = Interruption::Rule("stagnation");
}

impl Interrupt for Stagnation {
    fn check(&self) -> ControlFlow<Interruption> {
        self.flag.check()
    }
}

impl Listen<SolveScope> for Stagnation {
    // Each scope converges on its own, so each gets a fresh count.
    fn open(&self, _scope: &SolveScope) -> Opened<'_, SolveScope> {
        Opened::With(Box::new(Patience { rule: self, best: Mutex::new((f64::INFINITY, 0)) }))
    }
}

impl Listen<SolveScope> for Patience<'_> {
    fn open(&self, scope: &SolveScope) -> Opened<'_, SolveScope> {
        self.rule.open(scope)
    }
    fn hears(&self, _level: Level) -> bool {
        true                                       // it reads every event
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
# use inflight::Control;
# let run = |patience| {
#     let stagnation = Stagnation { patience, flag: Flag::new() };
#     solve(&mut [vec![1.0; 4], vec![1.0; 4]], Control::new(&stagnation, &stagnation))
# };
# assert!(run(5).is_ok());
# assert_eq!(run(0), Err(SolveError::Interrupted(Stagnation::INTERRUPTION)));
```

Pass it as both halves too, and publish its reason as a constant, so that a caller can match on it. Keep such rules to what the caller decides, as a budget or patience: a solver's own convergence test is its own ending.
