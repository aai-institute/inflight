# Instrumenting an algorithm

You write four things: what your algorithm reports, how its errors carry an interruption, a `Control` parameter on each entry point, and a call to inflight around each entry point's body. Your algorithm never learns what any listener does with a report.

The examples instrument one small solver; [`solver.rs`](https://github.com/aai-institute/inflight/blob/main/guides/solver.rs) holds it whole.

## 1. Name what you report

Write two plain enums: the parts of a run that have a start and an end (scopes), and the things that happen inside them (events). Give the call itself a scope too: every call is named by its root. Link them once, and name each kind of scope by hand.

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Level, Reports};
use std::fmt;

#[derive(Clone, Debug)]
pub enum SolveScope {
    Solve,                           // the call's root
    Sweep { block: usize },
    Smoothing(SmoothScope),          // a third-party inner algorithm, see step 6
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

- Events are owned values. Building one costs nothing when no listener hears it (step 4).
- Every scope and every event has a `Level`. A caller chooses how much detail to see, and the level decides whether they see a given scope or event. The four levels, from least detail to most:

  | Level | A scope at this level | An event at this level |
  |---|---|---|
  | `Warn` | none: a warning is an event | something the caller should know: a value was clamped, a direction was left unidentified |
  | `Info` | the call and its phases, such as setup and solve | what the call was given and what it produced: the problem's size, the method chosen, the final residual |
  | `Debug` | one part of a phase, such as one block | what that part saw |
  | `Trace` | anything finer | anything finer |

  A scope's level is what `level` returns, `Info` unless you override it. An event's level is chosen where you report it: `scope.warn(..)`, `info`, `debug` or `trace` (step 4). A log at `Info` writes the `Warn` and `Info` lines and hides the finer ones. Each open scope a log's threshold reaches has a row of its own, so make a scope of what a person would want a line for.
- `Display` is the wording a log writes: the scope's line as it opens, the event's line. Say what a person needs, with the numbers that identify it (a block, a column), in the library's own terms. In Python, a scope's progress row is labelled by its wording up to the first `: `, so put the name first and the parameters after it: `solve: 40 columns, tol = 1e-8` has the row `solve`.
- `name` is the same for every scope of a kind: `Sweep { block }` is `"sweep"` for every block. Listeners such as `Timings` sum under it.
- Give each entry point that reports something different its own scope enum: `reduce` has `ReductionScope`, `factor` has `FactorizationScope`. A listener written for one then cannot be passed to the other.
- An entry point that reports nothing and only checks still names its call, with a unit struct whose `Event` is `std::convert::Infallible`:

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

`check()?` turns an interruption into your error through `From<Interruption>`. `Interrupting` tells inflight which of your errors *are* that interruption, so the call ends interrupted with them and failed with any other:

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

An error that wraps another one forwards `interruption()` to it, so an interruption deep inside a wrapped error is still recognized. `From<Interruption>` and `interruption()` must agree (`E::from(r).interruption() == Some(r)`); debug builds assert it.

An interruption is imposed from outside. Your algorithm's own ending, such as a tolerance met or an iteration budget spent, stays in your own vocabulary.

## 3. Take a `Control`

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::Control;

pub fn solve(blocks: &mut [Vec<f64>], control: Control<'_, SolveScope>)
    -> Result<f64, SolveError>
# { todo!() }
```

A `Control` holds what may interrupt the call and what listens to it. Callers pass `Control::default()` for neither, `Control::new(&flag, &())` for a Ctrl-C flag, or `Control::new(&(flag, deadline), &(bar, log))` for two of each. Take one `Control` per entry point. A plain entry point beside it that takes none passes `Control::default()`, or, with the `tracing` feature, `Control::listening(&log::Spans::new("mylib"))`, so a Rust caller sees the log through a subscriber without passing a control; with none, the call opens nothing.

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

The second argument names the call: it is the root scope, and `call` is its side.

Inside a scope you have these calls:

| Call | Meaning |
|---|---|
| `scope.within(child, \|child\| ..)` | Run a part with its own start and end. |
| `scope.count(total, "unit")` | This scope's count, opened at none done; `count(None, "unit")` where the total is unknown. The `Work` it returns counts: `advance(by)`, in order across threads; `complete()`; `within(child, \|child\| ..)`, a part that is one unit; `part(k)`, a part worth `k` units. |
| `count.part(k)` | A part worth `k` units of the count, which fills as its own work goes, so the count keeps moving inside a part that is most of the work. `within(child, \|child\| ..)` runs it as a scope, whose own count fills it, an inlined inner call's too; `count(steps)`, for a part too small for a scope, counts steps of its own. Only `complete()`, or `Ok` from `within`, fills it to the last unit. |
| `scope.converge(tol)` | An iterative scope's convergence. The `Target` it returns takes each error estimate, `estimate(e)`. It does not add up across scopes, and may go back. |
| `scope.info(\|\| event)`, `warn`, `debug`, `trace` | Report an event at that level. The closure runs only if someone hears the level. `scope.event(level, \|\| event)` takes a level decided at run time. |
| `scope.hears(level)` | Whether anyone hears `level`, for work done only to report (a summary over a chunk). |
| `scope.check()?` | A safe point. Returns `Err(Interruption)` if the call's control interrupts it; tokens answer with `ControlFlow`, and inflight turns a `Break` into this `Err` so that it sits next to your own `?`. |
| `scope.nest(\|control\| inner(control))` | Run an instrumented inner algorithm inside this scope (step 6). |

A scope has one count: work counted in another unit is a part of its own, and debug builds panic on a second count. A resumed scope first advances by what its residue had done.

`try_run`, `within` and `nest` return what their closure returns. How a scope that `try_run` or `within` opened ends follows from that; you never close one by hand:

| The closure | The scope ends |
|---|---|
| returns `Ok` | completed |
| returns an error whose `interruption()` is `Some(reason)`, also an inner call's own interruption carried out with `?` | interrupted |
| returns any other error, even if the call was also interrupted (e.g. a parallel sibling was) | failed |
| panics | unwound, and the panic continues |

A scope an inner call opens under `nest` ends as that call ended, whatever `nest`'s closure returns after it.

Two runners return an `Outcome` instead, `Completed(result)` or `Interrupted { reason, residue }`, for a call that can be resumed (step 5): `inflight::run` for an infallible body, whose closure returns `Result<R, Interruption>`, and `run_fallible` for a body whose error is `Halt<E>` (an interruption or your own `E`). `Outcome::into_result()` turns an inner call's `Outcome` back into `Result<R, Interruption>` for `?`, and `Outcome::map` changes the result and keeps an interruption.

## 5. Hand back what an interrupted call leaves

A resumable algorithm keeps its state outside the closure and attaches it afterwards. `holding` makes it the result when the call completes and the residue when it is interrupted:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Control, Outcome};

pub struct Iterate {
    pub x: f64,
    pub k: u64,
}

pub fn iterate(mut state: Iterate, control: Control<'_, SolveScope>) -> Outcome<Iterate, Iterate> {
    inflight::run(control, SolveScope::Solve, |call| {
        while state.k < 100 {
            state.x /= 2.0;
            state.k += 1;
            let residual = state.x;
            call.trace(|| SolveEvent::Step { residual });
            call.check()?;
        }
        Ok(())
    })
    .holding(state)
}
# let seen = std::sync::atomic::AtomicU64::new(0);
# let cap = inflight::Rule::new("cap", |_: &SolveEvent| {
#     seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 9
# });
# let start = Iterate { x: 1.0, k: 0 };
# let Outcome::Interrupted { residue, .. } = iterate(start, Control::new(&cap, &cap)) else {
#     panic!("the cap interrupts it");
# };
# assert_eq!(residue.k, 10);
# let resumed = iterate(residue, Control::default());
# assert!(matches!(resumed, Outcome::Completed(Iterate { k: 100, .. })));
```

The caller resumes by passing the residue back in: `iterate(residue, control)`.

## 6. Call another instrumented algorithm

An inner algorithm takes a `Control` of *its* vocabulary. Say once how its scopes and events read in yours, then hand it the control `nest` makes:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
# #[derive(Clone, Debug)]
# pub enum SolveScope { Solve, Smoothing(SmoothScope) }
# #[derive(Clone, Debug)]
# pub enum SolveEvent { Smoothing(SmoothEvent) }
# impl inflight::Reports for SolveScope {
#     type Event = SolveEvent;
#     fn name(&self) -> &'static str { "solve" }
# }
use inflight::Level;

impl inflight::Nests<SmoothScope> for SolveScope {
    fn scope(inner: &SmoothScope) -> Self {
        Self::Smoothing(inner.clone())
    }
    fn event(inner: &SmoothEvent) -> SolveEvent {
        SolveEvent::Smoothing(inner.clone())
    }
    fn event_level(inner: Level) -> Level {
        match inner {
            Level::Warn => Level::Warn,                  // still something the caller should know
            _ => Level::Trace,                           // the rest sits below your phases
        }
    }
}

# let x = &mut [1.0];
# let smoothings = inflight::Collect::new(|event: &SolveEvent| Some(event.clone()));
# let control = inflight::Control::listening(&smoothings);
# let outcome = inflight::run(control, SolveScope::Solve, |call| {
call.nest(|control| smooth(x, control).into_result())?;
# Ok(())
# });
# assert_eq!(outcome, inflight::Outcome::Completed(()));
# assert_eq!(smoothings.into_inner().len(), 1);
```

- The inner call's root, read through `Nests`, opens a scope inside yours. The inner call's scopes and events join your tree beneath it, its root progress is that scope's progress, and its checks and interruptions are your call's.
- Each inner call through the control opens a scope of its own: two calls in one `nest` are two sibling scopes.
- An inner call may pair `control.interrupt()` with a token of its own. When only that token interrupts it, your body decides: handle its interruption and go on, or carry it out with `?`, and your call ends interrupted with that reason.
- The `Nests` impl lives on your type, so it works even when the inner events are another crate's. Every vocabulary whose scopes and events are `Clone` already reads itself unchanged.
- `scope.nest_inline(|control| ..)` runs an inner call that is your scope's own work: its root opens no scope, what it counts, converges on and reports is your scope's, and the scopes inside it open in yours.
- `scope.nest_as(inner_root, |inner| ..)` runs a part of your own code written in another vocabulary, in a root `inner_root` inside your scope.

## 7. Choose your safe points

A safe point is a `check()?`. inflight never preempts a thread: an interruption takes effect only where your code checks and returns the `Err`. You promise three things:

- **Nothing half-built shows.** Call `check()` only where an interruption leaves no state the caller would see half-built, including the residue you hand back.
- **Every `Err` goes up.** Return `check()`'s `Err` with `?`, or inside your own error, up to the call's root. A body that drops it and returns `Ok` would make the call `Completed` with a result the interruption cut short; debug builds panic there.
- **Every thread checks, and often.** A thread that does not check runs to its end, and the call returns only then: an interruption takes as long as the longest stretch between two checks on any thread. In Python, Ctrl-C waits that long too.

In return, inflight guarantees:

- **The first interruption holds for the whole call.** Once any check in a call returns `Err`, on any thread, every later check in that call returns the same `Err`, even if the tokens would now say `Continue`.
- **Nothing that checks the call outlives it.** A scope borrows the call, so it cannot move into a detached thread; when the call returns, every thread that could check it has ended.

Where to put them:

- Scopes and their counts are `Sync`: blocks run in parallel each call `blocks.within(..)` from their own thread, which counts finished blocks in order.
- **Keep scopes out of hot loops.** Passing a scope into a per-pivot loop cost approx-chol 2–3% of its instructions, even with no listener. Run the hot loop in chunks, and report and check between chunks:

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

- To report about a chunk, sum it up inside the loop (a counter or a maximum) and report the summary at the boundary. Sampling single iterations costs the same and says less.
- Report at the finest grain that is still cheap, at its level. Callers who want less set a coarser threshold; nobody can get more than you report.
- **Bound what a held part reports.** A log holds a part that runs on a worker thread until it closes, then writes it whole; per-iteration events at `Trace` in a part that runs long are held that long. Report a part's summary as it closes, not each of its steps, where steps are many.
- Many short tasks: one scope for the scheduler, its count advanced or a `part` completed per task, and a lazy event, rather than a scope per task. A long count keeps what each thread counted apart and is heard a few thousand times at most, so its threads seldom wait for each other.
- **Give each check some work.** A `Deadline` (and so Python's `Limits`) reads the clock at every check, about 15–20 ns: a build of 2¹⁸ blocks of 4 vertices, checking per block, ran 6% slower under a one-hour deadline. Behind 20 microseconds of work or more, a check costs under 0.1%; for many tiny pieces, check every few pieces rather than at each one.
