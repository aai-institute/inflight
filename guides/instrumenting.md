# Instrumenting an algorithm

You write four things: what your algorithm reports, how its errors carry an interruption, a control parameter on each entry point, and a call to inflight around each entry point's body. Your algorithm never learns what any listener does with a report.

## 1. Name what you report

Write two plain enums: the parts of a run that have a start and an end (scopes), and the things that happen inside them (events). Give the call itself a scope too: every call is named by its root. Link them once, and name each kind of scope by hand.

```rust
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

impl inflight::Reports for SolveScope {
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

impl fmt::Display for SolveScope { .. }          // "solve", "sweep 3", ..: a log's wording
impl fmt::Display for SolveEvent { .. }
```

- Events are owned values. Building one costs nothing when no listener hears it (step 4).
- `level` says how fine a scope is, by granularity: `Info` for the call and its phases, `Debug` for the parts inside a phase, `Trace` per iteration. A log at `Info` shows the phases; a scope's parts, its children at a finer level, add up to its bar. It is `Info` unless you say. An event's level is given where it is reported: `Warn` for a fact the caller should know (a clamp, a direction left unidentified), `Info` for what the call read and made, finer for what a part saw.
- `Display` is the wording a log writes: the scope's line as it opens, the event's line. Say what a person needs, with the numbers that identify it (a block, a column), in the library's own terms.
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
  ```

## 2. Let your error carry an interruption

`check()?` turns an interruption into your error through `From<Interruption>`. `Interrupting` tells inflight which of your errors *are* that interruption, so it can return `Outcome::Interrupted` for them and pass every other error through:

```rust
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
```

An error that wraps another one forwards `interruption()` to it, so an interruption deep inside a wrapped error is still recognized. `From<Interruption>` and `interruption()` must agree (`E::from(r).interruption() == Some(r)`); debug builds assert it.

An interruption is imposed from outside. Your algorithm's own ending, such as a tolerance met or an iteration budget spent, stays in your own vocabulary.

## 3. Take a control

```rust
pub fn solve<'c>(blocks: &mut [Vec<f64>], control: impl Into<ControlRef<'c, SolveScope>>)
    -> Result<Outcome<f64>, SolveError>
```

A `ControlRef` holds what may interrupt the call and what listens to it, borrowed from the caller. Callers build a `Control` and pass `&control`: `Control::new()` for neither, `Control::new().interruptible_by(&flag)` for a Ctrl-C flag, or `.interruptible_by(deadline).observed_by(&bar).observed_by(&log)` for two of each. Take one control per entry point. A plain entry point beside it that takes none passes `ControlRef::default()`, or, with the `tracing` feature, `ControlRef::listening(&log::Spans::new("mylib"))`, so a Rust caller sees the log through a subscriber without passing a control; with none, the call opens nothing.

## 4. Run the body inside inflight

```rust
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
```

The second argument names the call: it is the root scope, and `call` is its side.

Inside a scope you have these calls:

| Call | Meaning |
|---|---|
| `scope.within(child, \|child\| ..)` | Run a part with its own start and end. |
| `scope.count(total, "unit")` | This scope's count of a known total, stated as none done. The `Work` it returns counts: `advance(by)`, in order across threads; `complete()`; `within(child, \|child\| ..)`, a part that is one unit. |
| `scope.each("unit", items)` | The scope's work as items, each one unit and each after a safe point: `try_map`, `try_for_each`; `.named(\|index, item\| child)` runs each in a part; `.in_parallel(threads)` on a pool; `.prepare_serially(..).in_parallel(threads)` in two steps. |
| `count.each(items)` | A count's work as items of unequal size, run the same way: you state the total with `scope.count(total, "unit")` and advance it as each item gets done. |
| `scope.progress(done, total)`, `scope.advance(by, total)` | Set or add to a count whose total is unknown or grows; `total` is `Option<u64>`. |
| `scope.converge(tol)` | An iterative scope's convergence. The `Target` it returns takes each error estimate, `estimate(e)`. It does not add up across scopes, and may go back. |
| `scope.info(\|\| event)`, `warn`, `debug`, `trace` | Report an event at that level. The closure runs only if someone hears the level. `scope.event(level, \|\| event)` takes a level decided at run time. |
| `scope.hears(level)` | Whether anyone hears `level`, for work done only to report (a summary over a chunk). |
| `scope.check()?` | A safe point. Returns `Err(Interruption)` if the call's control interrupts it; tokens answer with `ControlFlow`, and inflight turns a `Break` into this `Err` so that it sits next to your own `?`. |
| `scope.nest(\|control\| inner(control))` | Run an instrumented inner algorithm inside this scope (step 6). |

A scope has one progress count: `count` opens it at none done, `progress` sets it and `advance` adds to it, so a resumed scope can set where it starts and then advance.

How a scope ends follows from what its closure returns; you never close one by hand:

| The closure | The scope ends | `try_run` returns |
|---|---|---|
| returns `Ok` | completed | `Ok(Outcome::Completed(..))` |
| returns an error whose `interruption()` is `Some(reason)` | interrupted | `Ok(Outcome::Interrupted { reason, .. })`, also for an inner call's own interruption carried out with `?` |
| returns any other error | failed | `Err(e)`, even if the call was also interrupted (e.g. a parallel sibling was) |
| panics | unwound | the panic continues |

An infallible body uses `inflight::run`, whose closure returns `Result<R, Interruption>` and which returns `Outcome<R>`. A body whose error is `Halt<E>` (an interruption or your own `E`) uses `run_fallible`. `Outcome::into_result()` turns an inner call's `Outcome` back into `Result<R, Interruption>` for `?`, and `Outcome::map` changes the result and keeps an interruption.

## 5. Hand back what an interrupted call leaves

A resumable algorithm keeps its state outside the closure and attaches it afterwards. `holding` makes it the result when the call completes and the residue when it is interrupted:

```rust
pub fn iterate<'c>(
    mut state: Iterate,
    control: impl Into<ControlRef<'c, SolveScope>>,
) -> Outcome<Iterate, Iterate> {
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
```

The caller resumes by passing the residue back in: `iterate(residue, control)`.

## 6. Call another instrumented algorithm

An inner algorithm takes a control of *its* vocabulary. Say once how its scopes and events read in yours, then hand it the control `nest` makes:

```rust
impl inflight::Within<SmoothScope> for SolveScope {
    fn scope(inner: &SmoothScope) -> Self {
        Self::Smoothing(inner.clone())
    }
    fn event(inner: &SmoothEvent) -> Option<SolveEvent> {
        Some(SolveEvent::Smoothing(inner.clone()))       // `None` drops a chatty event
    }
    fn event_level(_inner: Level) -> Level {
        Level::Trace                                     // its events sit below your phases
    }
}

call.nest(|control| smooth(x, control).into_result())?;
```

- The inner call's root, read through `Within`, opens a scope inside yours. The inner call's scopes and events join your tree beneath it, its root progress is that scope's progress, and its checks and interruptions are your call's.
- Each inner call through the control opens a scope of its own: two calls in one `nest` are two sibling scopes.
- An inner call may add a token of its own, `control.interruptible_by(&own)`. When only that token interrupts it, your body decides: handle its `Outcome::Interrupted` and go on, or carry it out with `?`, and your call ends interrupted with that reason.
- The `Within` impl lives on your type, so it works even when the inner events are another crate's. Every vocabulary already reads itself unchanged.
- `scope.within_as(inner_root, |inner| ..)` does the same for a part of your own code written in another vocabulary.

## 7. Choose your safe points

A safe point is a `check()?`. inflight never preempts a thread: an interruption takes effect only where your code checks and returns the `Err`. You promise three things:

- **Nothing half-built shows.** Call `check()` only where an interruption leaves no state the caller would see half-built, including the residue you hand back.
- **Every `Err` goes up.** Return `check()`'s `Err` with `?`, or inside your own error, up to the call's root. A body that drops it and returns `Ok` would make the call `Completed` with a result the interruption cut short; debug builds panic there.
- **Every thread checks, and often.** A thread that does not check runs to its end, and the call returns only then: an interruption takes as long as the longest stretch between two checks on any thread. In Python, Ctrl-C waits that long too.

In return, inflight guarantees:

- **The first interruption holds for the whole call.** Once any check in a call returns `Err`, on any thread, every later check in that call returns the same `Err`, even if the tokens would now say `Continue`.
- **Nothing that checks the call outlives it.** A scope borrows the call, so it cannot move into a detached thread; when the call returns, every thread that could check it has ended.

Where to put them:

- Scopes and their counts are `Sync`: blocks run in parallel each call `blocks.within(..)` from their own thread, which counts finished blocks in order. `call.each("blocks", ..).in_parallel(threads)` does that on a rayon pool, and stops starting blocks once one fails.
- **Keep scopes out of hot loops.** Passing a scope into a per-pivot loop cost approx-chol 2–3% of its instructions, even with no listener. Run the hot loop in chunks, and report and check between chunks:

  ```rust
  while done < total {
      let n = CHUNK.min(total - done);
      pivot(n);                                  // no scope in here
      done += n;
      pivots.advance(n);                         // `pivots` is `elimination.count(total, "pivots")`
      elimination.debug(|| FactorizationEvent::Fill { entries: stored() });
      elimination.check()?;
  }
  ```

- To report about a chunk, sum it up inside the loop (a counter or a maximum) and report the summary at the boundary. Sampling single iterations costs the same and says less.
- Report at the finest grain that is still cheap, at its level. Callers who want less set a coarser threshold; nobody can get more than you report.
- **Bound what a held part reports.** A log holds a part that runs on a worker thread until it closes, then writes it whole; per-iteration events at `Trace` in a part that runs long are held that long. Report a part's summary as it closes, not each of its steps, where steps are many.
- Many short tasks: one scope for the scheduler, its count advanced a chunk at a time, and a lazy event, rather than a scope per task. `each` checks before every item, so it suits items of a microsecond or more.
- **Give each check some work.** A `Deadline` (and so Python's `Limits`) reads the clock at every check, about 15–20 ns: a build of 2¹⁸ blocks of 4 vertices, checking per block, ran 6% slower under a one-hour deadline. Behind a microsecond of work or more, a check costs under 0.1%; for many tiny pieces, check every few pieces rather than at each one.
