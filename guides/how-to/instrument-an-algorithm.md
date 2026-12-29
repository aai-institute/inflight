# Instrument an algorithm

This guide makes an algorithm of yours interruptible and observable. You write four things: what it reports, how its errors carry an interruption, a `Control` parameter on each entry point, and a call to inflight around each entry point's body. Your algorithm never learns what a listener does with a report.

The examples instrument one small solver; [`solver.rs`](https://github.com/aai-institute/inflight/blob/main/guides/solver.rs) holds it whole.

## 1. Name what you report

Write two plain enums: the parts of a run that have a start and an end (scopes), and the things that happen inside them (events). The call itself is a scope too, its root.

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Level, Reports};
use std::fmt;

#[derive(Clone, Debug)]
pub enum SolveScope {
    Solve,                           // the call's root
    Sweep { block: usize },
    Smoothing(SmoothScope),          // a third-party inner algorithm
}

#[derive(Clone, Debug)]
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
    fn level(&self) -> Level {
        match self {
            Self::Solve => Level::Info,
            Self::Sweep { .. } => Level::Debug,
            Self::Smoothing(_) => Level::Trace,
        }
    }
}

impl fmt::Display for SolveScope {                // a log's wording
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sweep { block } => write!(f, "sweep {block}"),
            _ => f.write_str(self.name()),
        }
    }
}

impl fmt::Display for SolveEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Step { residual } => write!(f, "residual {residual:.1e}"),
            Self::Smoothing(SmoothEvent::Swept) => f.write_str("smoothed"),
        }
    }
}
```

- **Make a scope of what a person would want a line for,** since a log draws a row for each open scope it shows, and pick its [`Level`](crate::Level) by who wants to see it.
- **Word `Display` for a person,** in the library's own terms, with the numbers that identify the scope or event. In Python a progress row is labelled by the wording up to the first `: `, so put the name first: `solve: 40 columns, tol = 1e-8` has the row `solve`.
- **Give every scope of a kind the same `name`:** `Sweep { block }` is `"sweep"` for every block, and listeners such as `Timings` sum under it.
- **Give entry points that report different things their own enums.** A listener written for one then cannot be passed to the other.

An entry point that reports nothing and only checks still names its call:

```rust
#[derive(Clone, Debug)]
pub struct Counting;

impl inflight::Reports for Counting {
    type Event = std::convert::Infallible;
    fn name(&self) -> &'static str {
        "counting"
    }
}
# let outcome = inflight::run(inflight::Control::default(), Counting, |call| call.check());
# assert_eq!(outcome, inflight::Outcome::Completed(()));
```

## 2. Let your error carry an interruption

`check()?` turns an interruption into your error through `From<Interruption>`. [`Interrupting`](crate::Interrupting) tells inflight which of your errors *are* that interruption, so the call ends interrupted with them and failed with any other:

```rust
use inflight::Interruption;

#[derive(Debug)]
pub enum SolveError {
    Singular { block: usize },
    Interrupted(Interruption),
}

impl From<Interruption> for SolveError {
    fn from(reason: Interruption) -> Self {
        Self::Interrupted(reason)
    }
}

impl inflight::Interrupting for SolveError {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Self::Interrupted(reason) => Some(*reason),
            Self::Singular { .. } => None,
        }
    }
}
# use inflight::Interrupting;
# let reason = Interruption::Requested;
# assert_eq!(SolveError::from(reason).interruption(), Some(reason));
```

An error that wraps another one forwards `interruption()` to it. The two impls must agree (`E::from(r).interruption() == Some(r)`); debug builds assert it as each scope closes.

A standard error that gives the interruption as its `source()`, or wraps one that does, needs no method, only [`Sourced`](crate::Sourced). With thiserror:

```rust
use inflight::{Interruption, Sourced};

#[derive(Debug, thiserror::Error)]
pub enum SolveError {
    #[error("block {block} is singular")]
    Singular { block: usize },
    #[error("the solve was interrupted")]
    Interrupted(#[from] Interruption),
}

impl Sourced for SolveError {}
# use inflight::Interrupting;
# let reason = Interruption::Requested;
# assert_eq!(SolveError::from(reason).interruption(), Some(reason));
```

## 3. Take a `Control`

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::Control;

pub fn solve(blocks: &mut [Vec<f64>], control: Control<'_, SolveScope>)
    -> Result<f64, SolveError>
# { todo!() }
```

Take one [`Control`](crate::Control) per entry point. A plain entry point beside it passes `Control::default()`, or, with the `tracing` feature, `Control::listening(&log::Spans::new("mylib"))`, so a Rust caller sees the log through a subscriber.

## 4. Run the body inside inflight

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
# use inflight::Control;
# fn solve(blocks: &mut [Vec<f64>], control: Control<'_, SolveScope>) -> Result<f64, SolveError> {
inflight::try_run(control, SolveScope::Solve, |call| {
    let sweeps = call.count(blocks.len(), "blocks");        // the call's count, its total stated now
    let mut worst = 0.0_f64;
    for (block, x) in blocks.iter_mut().enumerate() {
        if x.is_empty() {
            return Err(SolveError::Singular { block });     // your own error, as usual
        }
        let residual = sweeps.within(SolveScope::Sweep { block }, |sweep| {
            let steps = sweep.count(10, "steps");
            let mut residual = 1.0;
            for _ in 0..10 {
                residual /= 2.0;
                steps.advance(1);
                sweep.trace(|| SolveEvent::Step { residual });
                sweep.check()?;                             // a safe point: the call may be interrupted here
            }
            Ok::<_, SolveError>(residual)
        })?;                                                // one block counted
        worst = worst.max(residual);
    }
    Ok(worst)
})
# }
# let solved = solve(&mut [vec![1.0], vec![1.0]], Control::default());
# assert_eq!(solved, Ok(0.5_f64.powi(10)));
# let failed = solve(&mut [vec![1.0], vec![]], Control::default());
# assert_eq!(failed, Err(SolveError::Singular { block: 1 }));
```

How a scope ends follows from what its closure returns; you never close one by hand. [`Scope`](crate::Scope) lists all you can do inside one. Beyond the solver above:

- **An iterative scope** reports how close it is with [`converge`](crate::Scope::converge).
- **A part that is most of the work** keeps the count moving with [`part`](crate::Work::part).
- **A body whose only error is an interruption** runs in [`run`](crate::run), which returns an [`Outcome`](crate::Outcome); use it to [hand back what an interrupted call leaves](crate::guide::how_to::resume_a_call).
- **An inner algorithm that is instrumented too** [joins your call](crate::guide::how_to::nest_an_algorithm).

## 5. Place the safe points

A safe point is a `check()?`. Put it where an interruption leaves nothing half-built, on every thread, and pass its `Err` up to the root. [How a call is interrupted](crate::guide::explanation::interruption) has the whole contract.

Keep scopes out of hot loops: passing one into a per-pivot loop cost approx-chol 2–3% of its instructions, even with no listener. Run the loop in chunks, and report and check between them:

```rust
# use inflight::{Control, Interruption, Outcome, Reports, Scope};
# struct Factorization;
# enum FactorizationEvent { Fill { entries: usize } }
# impl Reports for Factorization {
#     type Event = FactorizationEvent;
#     fn name(&self) -> &'static str { "factorization" }
# }
# const CHUNK: usize = 256;
# fn pivot(_n: usize) {}
# fn stored() -> usize { 0 }
# fn eliminate(elimination: &Scope<'_, Factorization>, total: usize) -> Result<usize, Interruption> {
let pivots = elimination.count(total, "pivots");
let mut done = 0;
while done < total {
    let n = CHUNK.min(total - done);
    pivot(n);                                  // no scope in here
    done += n;
    pivots.advance(n);
    elimination.debug(|| FactorizationEvent::Fill { entries: stored() });
    elimination.check()?;
}
# Ok(done)
# }
# let outcome = inflight::run(Control::default(), Factorization, |call| eliminate(call, 1000));
# assert_eq!(outcome, Outcome::Completed(1000));
```

- **Give each check some work.** A `Deadline`, and so Python's `Limits`, reads the clock at every check, about 15–20 ns. Behind 20 microseconds of work a check costs under 0.1%; a build of 2¹⁸ blocks of 4 vertices that checked at each block ran 6% slower.
- **Sum a chunk up** in a counter or a maximum and report that. Sampling single iterations costs the same and says less.
- **Report the finest grain that is still cheap,** at its level: a caller can ask for less, never for more.
- **For many short tasks,** use one scope and advance its count per task, not a scope per task.
- **Bound what a part on a worker thread reports.** A log holds it until the part closes, so where steps are many, report their summary.
