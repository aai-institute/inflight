# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- **Breaking:** safe code in other crates can no longer call `I::from_usize` through a `ListedIndex` bound; convert to a concrete index type with `TryFrom`.
- **Breaking:** `Schedule::map` and `Schedule::map_init` ask `Send` of `f`, which they now move into each task's loop instead of reaching it through references, a load on every item: a 160M `f64` gather at 4 threads, 0.20 s → 0.165 s.

## [0.5.0] - 2026-12-01

### Added

- `Threads::group_by_key`: indices grouped by a `u32` key, stable, as where each key's run starts and a `Permutation`, which only the grouping builds, so no two positions share an image.
- `Threads::group_by_key_carrying`: the grouping with columns brought into the grouped order, the first two carried through its passes rather than gathered after.
- `Permutation::gather` and `Permutation::scatter`: values through a permutation and back under `Threads`, the scatter's slots each written once, by construction.

### Changed

- `Threads::try_for_each_item` runs every item before one that fails, and returns the error of the earliest that failed: where whether an item fails depends on the item alone, the error a serial loop returns, at any thread count.
- **Breaking:** `testing::assert_pool_independent` returns the one-thread value, so a caller checks it further without another run; a test that ends with the call needs a semicolon.

## [0.4.0] - 2026-11-28

### Added

- `Threads::places`: output whose size shows only once computed, such as rows grouped by key, placed bucket by bucket and in input order within each, whatever the thread count.

### Changed

- **Breaking:** `testing::assert_pool_independent` requires an `Eq` result; pass floats as bits, such as `f64::to_bits`.
- `testing::assert_pool_independent` reruns one pool with more threads than cores.

## [0.3.1] - 2026-11-27

### Added

- `Threads::map_chunks`: `for_each_chunk` returning each chunk's result, in input order.

## [0.3.0] - 2026-11-25

### Removed

- `parallel::instrument_task` and `parallel::testing::peak`: the thread count inside tasks is now a check of inflight's own tests. The `testing` feature no longer instruments every task of a loop, which cost its users' benchmarks; it keeps `assert_pool_independent` and `in_pool`.

## [0.2.0] - 2026-11-25

### Added

- `rayon` feature: `parallel`, parallel work whose results do not depend on the thread count, moved from schwarz-precond, approx-chol and within.
  - `Threads` is a thread budget, and each loop that splits work is a method on it. `for_each_chunk` runs a closure over chunks of any `Split` input, such as zipped slices. `for_each_item` and `try_for_each_item` hand each item to a closure, at most the budget's threads at once. `schedule` maps items in tasks of at least a grain, each item under the budget its task leaves it.
  - `fold_tree` sums an input's items in a binary tree fixed by their count. `Blocks` cuts an input into `fold_leaves` blocks of a length, each told where it starts; zipped with state, such as `Accumulators` whose first is the output, each leaf owns its own.
  - `Split` is what the loops cut, and its `Item` what a loop over items hands; `Pieces`, `Chunks` and `Blocks` cut buffers alongside. `par_split` cuts an input adaptively on rayon's whole pool.
  - `Workspaces` and `Regions` lay out stack room for tasks that run at once.
  - `Disjoint` lets tasks write one slice at once. `Partition::new` checks a partition's sets disjoint once, or says why not in a `PartitionError`; `Disjoint::claims` hands each set's `Claim` out once, and `Partition::claim` one set's claim of a slice held alone.
  - `isolated` runs work on a pool of its own, entered from outside every pool, so a worker waiting on it steals nothing. `instrument_task` marks a task of a loop that splits work on rayon itself.
- `testing` feature: `parallel::testing::peak` counts the threads inside tasks at once on a pool of its own, and `assert_pool_independent` checks that a result does not depend on the pool.

### Changed

- `unsafe_code` is denied rather than forbidden: `parallel::disjoint` alone allows it.
- docs.rs documents every feature.
- `Deadline::at` and `Outcome::holding` are `const`; pure getters and constructors are `#[must_use]`; fallible and panicking functions document when in `# Errors` and `# Panics`.

## [0.1.1] - 2026-11-23

No changes to the crate. Released to check publishing from CI through crates.io trusted publishing.

## [0.1.0] - 2026-11-23

First release.

### Added

- `Observer`, which hears what a computation reports and answers its checks with `Continue` or `Break(Stop)`; pairs combine observers.
- `run`, `try_run` and `run_fallible`, which run a computation as one call whose first stop holds for the rest of the call.
- Scopes: `within`, `within_as`, `under` and `nest` open typed parts that report progress and events and end as completed, stopped, failed or unwound; `Observer::open` picks what hears each part.
- `Outcome::Completed` and `Outcome::Stopped { reason, residue }`, with `Outcome::holding` for state a stopped computation can resume from.
- `Stop` causes `Signal`, `Deadline`, `Requested` and `Rule(name)`, and the `Flag` and `Deadline` observers.
- A debug build panics when a body swallows a `check()` stop and returns `Ok`.
- `pyo3` feature: `interruptible` and `interruptible_with` stop a computation on Ctrl-C while it runs with the GIL released; `Limits` turns a `timeout` into a stop; `ProgressCallback` hands progress to a Python `progress(done, total)`; `Stop` converts to `PyErr`.

[Unreleased]: https://github.com/aai-institute/inflight/compare/v0.5.0...HEAD
[0.5.0]: https://github.com/aai-institute/inflight/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/aai-institute/inflight/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/aai-institute/inflight/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/aai-institute/inflight/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/aai-institute/inflight/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/aai-institute/inflight/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/aai-institute/inflight/releases/tag/v0.1.0
