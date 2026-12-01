# inflight

Primitives for numerical libraries: stop a running computation at the safe points it chooses and learn why it stopped, and run parallel work whose results do not depend on the thread count.

`inflight` is the shared control and observation layer between long-running numerical libraries and their callers, including callers in Python. A library takes one `&dyn Observer<SolveScope>`, reports what it does, and checks it at its safe points. The caller decides what that observer is: a Ctrl-C flag, a deadline, a progress bar, a rule of its own, or any combination of these.

## Design

- **The computation chooses its safe points.** These are places where stopping leaves a well-defined state. The caller only decides *whether* to stop there. Stopping is cooperative: inflight never preempts a thread, so a stop takes effect at the next safe point on each thread, and the library must return the stop it is handed. The contract is in [`guides/instrumenting.md`](guides/instrumenting.md#7-choose-your-safe-points).
- **Observing means choosing, not changing.** An observer hears what the computation reports and answers checks with `Continue` or `Break(Stop)`. It never gets write access to the computation.
- **A stop is an outcome, not an error.** A call returns `Outcome::Completed(result)` or `Outcome::Stopped { reason, residue }`. The residue is whatever the computation can hand back: nothing, or state you can resume from. An error the computation raised on its own still comes back as an error.
- **The observer is an explicit parameter.** There is no ambient or thread-local state, so it reaches rayon workers and nested calls unchanged.
- **One call latches.** The first stop holds for the rest of the call, so an observer that later reads `Continue` again cannot resume a half-stopped computation.

## Library side

A computation names what it reports with two enums, its scopes and its events, and runs its body inside inflight:

```rust
impl inflight::Reports for SolveScope {
    type Event = SolveEvent;
}

pub fn solve(observer: &dyn Observer<SolveScope>) -> Result<Outcome<Solution>, SolveError> {
    inflight::try_run(observer, |call| {
        call.within(SolveScope::Sweep { block }, |sweep| {
            sweep.progress(done, Some(n));
            sweep.event(|| SolveEvent::Step { residual });  // built only if someone listens
            sweep.check()?;                                  // a safe point
            Ok(())
        })?;
        Ok(solution)
    })
}
```

A scope ends as its closure returns: completed, stopped, failed or unwound. An error that carries the call's stop (`SolveError: Stopping`) makes the call `Outcome::Stopped`; any other error is returned as is. `run` is the same for a body whose only error is a stop, `Outcome::holding(state)` hands a resumable computation's state back, and `scope.nest(..)` runs another instrumented algorithm inside a scope of its own. See [`guides/instrumenting.md`](guides/instrumenting.md).

## Caller side

```rust
use inflight::{Deadline, Flag, Stop};
use std::time::Duration;

let cancel = Flag::new();                      // raise from another thread: cancel.raise(Stop::Requested)
let outcome = solve(&(&cancel, Deadline::after(Duration::from_secs(30))))?;
match outcome {
    Outcome::Completed(solution) => ..,
    Outcome::Stopped { reason: Stop::Deadline, .. } => ..,
    Outcome::Stopped { reason, .. } => ..,
}
```

Observers implement only the `Observer` methods they need: `check`, `event`, `progress`, `closed`, and `open`, which decides what hears a scope that starts. Pairs combine observers. Also included:

- `Flag` and `Deadline` stop any computation.
- A rule of your own stops with `Stop::Rule(name)`, so its stop can be told apart from a cancel.

See [`guides/observing.md`](guides/observing.md).

## Python (`pyo3` feature)

`interruptible` runs the work beside the main thread with the GIL released. The main thread checks for signals every 50 ms. If Python's signal handler raises, the work's `Flag` stops it at its next safe point, and the handler's exception is raised.

```rust
let outcome = inflight::interruptible(py, |signal| solve(signal))?;
```

`interruptible_with` also runs a hook on the main thread at every wake and once after the work ends. If the hook raises, the work stops and that exception is raised.

Two observers turn a Python function's keyword arguments into inflight:

- `Limits::new(timeout)?` stops any computation after `timeout` seconds, raising `TimeoutError`; a bad `timeout` is a `ValueError`.
- `ProgressCallback::new(progress)` hands the call's own progress to a Python `progress(done, total)`, and `ProgressCallback::summing(progress, |scope| ..)` the summed progress of the scopes it picks. Call its `report(py)` from `interruptible_with`'s hook; it calls Python only when the progress moved, and does nothing without a callable.

```rust
let limits = inflight::Limits::new(timeout)?;
let progress = inflight::ProgressCallback::new(progress);
let outcome = inflight::interruptible_with(py, |py| progress.report(py), |signal| {
    solve(&(signal, (&limits, &progress)))
})?;
```

`Stop` converts to `PyErr`: `Signal` to `KeyboardInterrupt`, `Deadline` to `TimeoutError`, `Requested` and `Rule` to `InterruptedError`.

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
