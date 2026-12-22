# Interrupting and listening

A caller hands an instrumented call one `Control`: the tokens that may interrupt it, and the listeners that hear what it reports.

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

The two halves are separate on purpose:

- **Listeners never interrupt.** A caller can pass a deadline without a listener, or a progress bar without a deadline, and a listener cannot cut a call short by accident.
- **An interruption is imposed from outside.** A solver's own ending, such as a tolerance met, stays in the solver's vocabulary; `Interruption` names only what the caller imposed.

## Interruption tokens

Implement `Interrupt`, one method:

| Method | Called | Returns |
|---|---|---|
| `check(&self) -> ControlFlow<Interruption>` | at each safe point | `Break(reason)` to interrupt the call there |

Ready-made:

| Token | Interrupts |
|---|---|
| `()` | never |
| `Flag` | with the reason it was raised with (`flag.raise(Interruption::Requested)`, or `Interruption::Signal` from `interruptible`) |
| `Deadline::after(d)`, `Deadline::at(t)` | with `Interruption::Deadline` |
| `(a, b)` | when either does; `a` is asked first |

`&t` and `Box<dyn Interrupt>` are tokens too.

## Listeners

Implement `Listen<S>`, where `S` is the algorithm's scope enum, and only the methods you need. All of them have defaults.

| Method | Called | Default |
|---|---|---|
| `hears(&self, level: Level) -> bool` | before an event is built: does this listener take events at `level`? | `false`, it takes none |
| `event(&self, level: Level, event: &S::Event)` | for each event at a level it `hears` | ignores it |
| `progress(&self, progress: Progress)` | when a scope's count opens or moves: done, total, unit | ignores it |
| `converge(&self, convergence: Convergence)` | when a scope reports how close it is | ignores it |
| `closed(&self, closed: Closed)` | once, when a scope ends | ignores it |
| `open(&self, scope: &S) -> Opened<'_, S>` | when a scope starts, the call's root included | `Opened::Same` |

Ready-made:

| Listener | Hears |
|---|---|
| `()` | nothing |
| `Timings::new()` | the time spent in each kind of scope; `totals()` maps each `Reports::name` to its summed time |
| `Collect::new(\|event\| ..)` | the events its closure picks, as it maps them; `into_inner()` hands them over in order |
| `Tally::summing(\|scope\| ..)`, `Tally::new()` | one count over the call: the summed progress of the scopes it picks, or the call's own; `.with_total(total)` states the total; `.on_progress(\|done, total\| ..)` hands each count that moved to a closure on the reporting thread, else `poll()` reads it |
| `log::Log::new(sink, threshold, bars)` | the call as a log, the lines at or above `threshold`, into a `log::Sink`; see [the log](#the-log) |

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Collect, Control, Timings};

# let mut blocks = vec![vec![1.0; 4]; 2];
let timings = Timings::new();
solve(&mut blocks, Control::new(&(), &timings))?;
let sweeping = timings.totals().get("sweep").copied().unwrap_or_default();

let residuals = Collect::new(|event: &SolveEvent| match event {
    SolveEvent::Step { residual } => Some(*residual),
    SolveEvent::Smoothing(_) => None,
});
solve(&mut blocks, Control::new(&(), &residuals))?;
let residuals = residuals.into_inner();
# assert!(timings.totals().contains_key("sweep"));
# assert_eq!(residuals.len(), 20);
# Ok::<(), SolveError>(())
```

Scopes that run at once each add their own time to `Timings`, so a sum may exceed the call's.

## A rule on what the call reports

A rule listens, decides, and interrupts at the next safe point. `Rule` is one value that does both: pass it as both halves.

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

It interrupts with `Interruption::Rule(name)`, so a caller can tell it from a cancel. Its closure only decides: only the algorithm knows where ending is safe, and it asks at its next safe point.

## A rule per scope

A rule that keeps state per scope is a listener that hands each scope a fresh child in `open`, and a `Flag` the children raise; one scope's verdict interrupts the whole call. Keep such rules to what the caller decides, as a budget or patience; a solver's own convergence test is its own ending, not an interruption:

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

Pass it as both halves too: `Control::new(&stagnation, &stagnation)`. Publish its reason as a constant, as `INTERRUPTION` here, so that a caller can match on it.

## A listener

Implement `event`, `progress` or `closed`. By default you hear every scope of the call, with the same listener:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Closed, Listen, Reports};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Default)]
pub struct Closes(AtomicU64);

impl<S: Reports> Listen<S> for Closes {
    fn closed(&self, _closed: Closed) {
        self.0.fetch_add(1, Relaxed);
    }
}
# let closes = Closes::default();
# solve(&mut [vec![1.0; 4], vec![1.0; 4]], inflight::Control::listening(&closes)).unwrap();
# assert_eq!(closes.0.into_inner(), 5); // the call, two sweeps, two smoothings
```

## State per scope

`open` decides what hears a scope that starts. It is asked for the call's root too, so `Skip` there skips the whole call.

| `open` returns | Meaning |
|---|---|
| `Opened::Same` | This listener hears it, as it hears its parent. The default. |
| `Opened::Skip` | Nothing of yours hears it, nor anything inside it. |
| `Opened::With(Box::new(child))` | `child`, a fresh listener, hears it and everything inside it. |

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Closed, Listen, Opened};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

#[derive(Default)]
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
# let timer = SweepTimer::default();
# solve(&mut [vec![1.0; 4]], inflight::Control::listening(&timer)).unwrap();
```

## Wrapping another listener

A wrapper decides what hears a child by asking the listener it wraps through `hear`, which returns `None` for `Skip` and the child to wrap otherwise:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{hear, Closed, Listen, Opened, Reports};

pub struct Quiet<L>(pub L);                        // passes on no events and no progress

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
# let timings = inflight::Timings::new();
# solve(&mut [vec![1.0; 4]], inflight::Control::listening(&Quiet(&timings))).unwrap();
# assert_eq!(timings.totals().len(), 3);
```

## Combining and reusing

- `&(a, b)` passes two listeners; both hear everything, `a` first. Nest pairs for more: `&(a, (b, c))`. Tokens pair the same way.
- `&l` and `Box<dyn Listen<S>>` are listeners too. An optional listener: `let shown: &dyn Listen<S> = bar.as_ref().map_or(&(), |b| b);`

## The log

A log is a listener that writes a call as a person reads it: each scope opening with its wording (`Display`), the events inside indented beneath, each scope closing with how it ended and its time. A threshold keeps the lines at or above a `Level`; the scopes it hides pass their events up to the nearest one it shows.

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{log, Control, Level};
use std::sync::Arc;

struct Stderr;

impl log::Sink for Stderr {
    fn record(&self, record: log::Record) {
        eprintln!("{record}");                     // indented, "sweep done in 1.2 ms"
    }
}

# let mut blocks = vec![vec![1.0; 4]; 2];
let log = log::Log::new(Arc::new(Stderr), Level::Info, false);
solve(&mut blocks, Control::listening(&log))?;
# Ok::<(), SolveError>(())
```

- **Parallel scopes stay whole.** Lines from the thread that opened the call are written as they happen. A scope opened on another thread, or beside a sibling still open, is held and written whole when it closes, after a sibling that is being written as it happens.
- **Rows.** With `bars`, each scope the threshold reaches has a row from its opening to its closing: the sink hears `Bar::Opened` with the scope's text, its depth and the row it sits under, then `Bar::Count` and `Bar::Converging` as the scope itself reports them, and `Bar::Closed`. Nothing is summed: a scope that reports neither has a row that shows only how long it has run.
- **`tracing`.** With the `tracing` feature, `log::Spans::new(target)` reports the call as `tracing` spans and events at their levels.

## Python

`interruptible(py, |signal| ..)` hands the work a `Flag` that a signal raises: pass it as a token. `logged(py, logger, timeout, work)` adds a timeout and the log, handed to a Python logger, its rows drawn by tqdm on a console. See the README.

## Rules that hold

- **Every method takes `&self` and may be called from several threads at once.** Keep state in atomics or behind a mutex; `Interrupt` and `Listen` require `Sync`.
- **A token is asked once per safe point.** The first interruption holds for the rest of the call.
- **`closed` is called once per scope you heard open, last.** It still comes if your neighbour in a pair panics in its `open` or `closed`.
- **Events one thread reports arrive in the order it reported them.** Events from several threads, into one scope or into scopes running in parallel, interleave and may arrive at once: give an event the identity it needs (a block, a column) to be put in order. One scope's count is reported in order.
- **A panic in your listener or token** propagates like a panic in the algorithm. If one happens while another panic is already unwinding, inflight swallows the second so that the process does not abort.
