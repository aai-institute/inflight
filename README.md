# inflight

Primitives for numerical libraries: interrupt a running computation at the safe points it chooses and learn why it ended, hear what it reports, and run parallel work whose results do not depend on the thread count.

`inflight` is the shared control and observation layer between long-running numerical libraries and their callers, including callers in Python. A caller builds one `Control` and lends it to the call; the library takes it as a `ControlRef<'_, SolveScope>`, reports what it does, and checks it at its safe points. The caller decides what goes in it: tokens that may interrupt the call (a Ctrl-C flag, a deadline, a rule of its own) and listeners that hear it (a progress bar, timings, a log), any combination of each.

## Design

- **The computation chooses its safe points.** These are places where ending leaves a well-defined state. The caller only decides *whether* to interrupt there. Interruption is cooperative: inflight never preempts a thread, so an interruption takes effect at the next safe point on each thread, and the library must return the interruption it is handed. The contract is in [`guides/instrumenting.md`](guides/instrumenting.md#7-choose-your-safe-points).
- **Interrupting and listening are separate.** A token answers checks with `Continue` or `Break(Interruption)` and hears nothing; a listener hears what the computation reports and can never interrupt it. Neither gets write access to the computation.
- **An interruption is an outcome, not an error.** A call returns `Outcome::Completed(result)` or `Outcome::Interrupted { reason, residue }`. The residue is whatever the computation can hand back: nothing, or state you can resume from. An error the computation raised on its own still comes back as an error, and its own ending (a tolerance met) stays in its own vocabulary.
- **The control is an explicit parameter.** There is no ambient or thread-local state, so it reaches rayon workers and nested calls unchanged.
- **Every call is named.** A call runs under its root scope, so listeners hear it like any other scope.
- **One call latches.** The first interruption holds for the rest of the call, so a token that later reads `Continue` again cannot resume a half-interrupted computation.

## Library side

A computation names what it reports with two enums, its scopes and its events, and runs its body inside inflight:

```rust
impl inflight::Reports for SolveScope {
    type Event = SolveEvent;
    fn name(&self) -> &'static str { .. }                  // "solve", "sweep", ..
    fn level(&self) -> Level { .. }                        // Info for a phase, Debug for its parts
}

pub fn solve<'c>(
    control: impl Into<ControlRef<'c, SolveScope>>,
) -> Result<Outcome<Solution>, SolveError> {
    inflight::try_run(control, SolveScope::Solve, |call| {
        let blocks = call.count(n_blocks, "blocks");                  // states its total as it opens
        blocks.within(SolveScope::Sweep { block }, |sweep| {          // a part, counted once it completes
            sweep.trace(|| SolveEvent::Step { residual });            // built only if heard
            sweep.check()?;                                           // a safe point
            Ok(())
        })?;
        Ok(solution)
    })
}
```

An iterative scope reports how close it is with `scope.converge(tol).estimate(estimate)`, which a bar shows as the way to `tol`. Work that is the same for each of many items is `scope.each("blocks", blocks).named(|block, _| SolveScope::Sweep { block })`: `try_map` runs them in order, `.in_parallel(threads)` on a pool, each counted, each after a safe point.

A scope ends as its closure returns: completed, interrupted, failed or unwound. An error that carries an interruption (`SolveError: Interrupting`) makes the call `Outcome::Interrupted` with that reason; any other error is returned as is. `run` is the same for a body whose only error is an interruption, `run_fallible` for one whose error is `Halt<E>`, `Outcome::holding(state)` hands a resumable computation's state back, and `scope.nest(|control| inner(control))` runs another instrumented algorithm inside this one, its root a scope of this call. See [`guides/instrumenting.md`](guides/instrumenting.md).

## Caller side

```rust
use inflight::{Control, Deadline, Flag, Interruption, Timings};
use std::time::Duration;

let cancel = Flag::new();                      // raise from another thread: cancel.raise(Interruption::Requested)
let timings = Timings::new();
let control = Control::new()
    .interruptible_by(&cancel)
    .interruptible_by(Deadline::after(Duration::from_secs(30)))
    .observed_by(&timings);
let outcome = solve(&control)?;
match outcome {
    Outcome::Completed(solution) => ..,
    Outcome::Interrupted { reason: Interruption::Deadline, .. } => ..,
    Outcome::Interrupted { reason, .. } => ..,
}
```

Tokens implement `Interrupt`, one method, `check`. Listeners implement only the `Listen` methods they need: `event`, `counting`, `progress`, `converge`, `closed`, `hears`, which says which levels of events it hears, and `open`, which decides what hears a scope that starts. A `Control` takes any number of each. Also included:

- `Flag` and `Deadline` interrupt any computation.
- `Timings` sums the time spent per scope name, and `Collect` keeps the events a closure picks.
- `Tally` is one progress count over a call, its own or the summed progress of the scopes it picks: a closure hears each count that moved (`on_progress`), or a UI loop polls it (`poll`). `Control::new().observed_by(&tally)` passes it with no interrupt.
- `Rule` is a rule of your own on what the call reports, added as both token and listener; it interrupts with `Interruption::Rule(name)`, so it can be told apart from a cancel.
- `log::Log` writes the call as a log; see below.

See [`guides/observing.md`](guides/observing.md).

## The log

A call's log is its scopes and events as lines a person reads top to bottom: the library's own wording (`Display`), indented by depth, each scope closing with its time. A threshold keeps the lines at or above a `Level`; a scope's parts are its children at a finer level. [within](https://github.com/py-econometrics/within)'s, at `Info`:

```text
setup
  design: 1000000 observations, 3 terms, 104357 coefficients, unweighted
  term 0: 100000 levels, intercept, eliminated
  term 1: 10 levels, intercept
  term 2: 4347 levels, intercept
  0 unidentified directions
  preconditioner: diagonal (climbs on residual ratio above 0.7 for 4 iterations) → schwarz
setup done in 82.7 ms
solve: 1 column, tol = 1e-9, maxiter = 1000
  converged 1 of 1, 6 iterations, largest normal-eq residual (metric, estimate) 2.85e-9
solve done in 881.4 ms
```

Each scope at `Info` that counts its work or converges gets a bar, by one rule: its own count once it reports one, else the convergence in it, else its parts' counts summed. `Tally::new()` counts by the same rule.

- `log::Log::new(sink, threshold, bars)` is a listener that writes into a `log::Sink` of your own, one `Record` per line and each bar's changes. A worker thread's scopes are held and written whole as they close, so parallel parts never interleave.
- With the `tracing` feature, `log::Spans::new("mylib")` reports the call as `tracing` spans and events under that target, at their levels; pass it to a plain entry point's call, `ControlRef::listening(&Spans::new("mylib"))`: where no subscriber keeps any of it, the call opens nothing.
- With the `console` feature, `log::console()` is a `tracing-subscriber` layer that writes those spans to stderr as the log, with bars on a terminal:

  ```rust
  use tracing_subscriber::{filter::Targets, prelude::*};

  let filter = Targets::new().with_target("mylib", tracing::Level::INFO);
  tracing_subscriber::registry().with(filter).with(inflight::log::console()).init();
  ```

  Filter the registry, not the layer alone: `tracing` places an event under its parent span only where the layer sees that span.

## Python (`pyo3` feature)

`interruptible` runs the work beside the main thread with the GIL released. The main thread checks for signals every 50 ms. If Python's signal handler raises, the work's `Flag` interrupts it at its next safe point, and the handler's exception is raised.

```rust
let outcome = inflight::interruptible(py, |signal| solve(&Control::new().interruptible_by(signal)))?;
```

`interruptible_with` also runs a hook on the main thread at every wake and once after the work ends. If the hook raises, the work is interrupted and that exception is raised.

Two types turn a Python function's keyword arguments into inflight:

- `Limits::new(timeout)?` is a token that interrupts any computation after `timeout` seconds, raising `TimeoutError`; a bad `timeout` is a `ValueError`.
- `ProgressCallback::new(progress)` is a listener that hands the call's own progress to a Python `progress(done, total)`, and `ProgressCallback::summing(progress, |scope| ..)` the summed progress of the scopes it picks; `.with_total(total)` states the total, for a caller that knows it before its stages start, and `ProgressCallback::from_tally(progress, tally)` takes a library's own `Tally`. Call its `report(py)` from `interruptible_with`'s hook, on one thread; it calls Python only once a scope has reported, never twice in a call with the same numbers, and does nothing without a callable. A reused callback hears each call alone; if calls overlap, only the latest is heard, so give overlapping calls separate callbacks.

```rust
let limits = inflight::Limits::new(timeout)?;
let progress = inflight::ProgressCallback::new(progress);
let outcome = inflight::interruptible_with(py, |py| progress.report(py), |signal| {
    solve(&Control::new().interruptible_by(signal).interruptible_by(&limits).observed_by(&progress))
})?;
```

`Interruption` converts to `PyErr`: `Signal` to `KeyboardInterrupt`, `Deadline` to `TimeoutError`, `Requested` and `Rule` to `InterruptedError`.

## Parallel work (`rayon` feature)

`parallel` runs work on rayon's pool so that its results do not depend on how many threads run it:

- `Threads` is a thread budget, and every loop that splits work is a method on it: `for_each_chunk` runs a closure over chunks of an input, `map_chunks` maps each chunk to one result and returns the results in order, `for_each_item` and `try_for_each_item` over its items, handed as `Split::Item`, at most the budget's threads at once.
- `fold_tree` sums its input's items in a binary tree fixed by their count, never by the thread count; `Blocks` cuts an input into blocks of a length, each a leaf with where it starts, and zipped with state, such as `Accumulators`, each leaf owns its own. `Split` is what they cut: slices, ranges, tuples of up to four of them, `Pieces`, `Chunks` and `Blocks`.
- `Workspaces` and `Regions` lay out stack room for tasks that run at once.
- `Disjoint` lets tasks write one slice at once, each set of a `Partition` through its own claim; the sets are checked disjoint once, when built. A `Permutation`'s scatter writes one slice at once too, its images disjoint by construction.
- `places` is for output whose size shows only once computed, such as rows grouped by key: each chunk of an input tallies its entries per bucket into `Places`, whose `place` hands each chunk its `Slots`, the runs of one output the tally gave it. Where `Disjoint` takes sets known up front, `Places` finds them by counting.
- `group_by_key` groups items by a `u32` key on `Places`, stable, and returns where each key's run starts and the order as a `Permutation`, which only the grouping builds; `group_by_key_carrying` brings columns into the grouped order, the first two carried through the grouping's passes. Its `gather` and `scatter` move values through it and back, the scatter's tasks each writing the slots of their positions' images.
- `isolated` runs work on a pool of its own, so a worker waiting on it cannot steal a job that waits on it.

The `testing` feature adds `testing::assert_pool_independent`, which checks that a result does not depend on the pool, and `testing::in_pool`, which runs a test in a fresh pool of a given size.

## Development

```sh
pixi install
pixi run test   # cargo test --all-features
pixi run lint   # clippy, warnings denied
pixi run smells # clippy with stricter thresholds, advisory
```

## License

MIT
