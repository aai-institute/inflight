# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- `Schedule::map` and `map_init` hand a task its next items once it is done with the last: heavy items side by side run at once, where they could share a task and leave the other threads idle, and a count that is not a power of two uses all its threads. The items may come from any iterator, not only one rayon can split.

## [0.9.5] - 2026-12-29

### Fixed

- Python: `interruptible`, `interruptible_with` and `logged` run their work on the calling thread where the OS refuses them one, as at a container's thread limit; they panicked. A `timeout` still interrupts it; a signal and the log wait for its end (#155).

## [0.9.4] - 2026-12-29

### Added

- `InterruptingError`: `impl InterruptingError for MyError {}` makes a standard error `Interrupting`; its interruption is found among its `source()`s, so it needs no `interruption()` of its own. `Interruption` is a standard error, so thiserror's `#[from]` takes it (#152).

### Changed

- Debug builds check that an error type keeps its interruption as every scope closes, not only in a call that was interrupted (#152).
- `Schedule::map_init` no longer asks `Send` of its `init`.
- Other crates can no longer call the undocumented `I::fits` through a `ListedIndex` bound; use `TryFrom` on a concrete index type.

## [0.9.3] - 2026-12-25

### Changed

- `pack::ParallelPacks`: a thread takes the next pack whenever it is done with one. Packs were dealt out beforehand, so five packs on four threads took as long as two one after another (#148).

## [0.9.2] - 2026-12-25

### Added

- `pack::ParallelPacks::with_first_packs(n)` runs only a block's first `n` packs at once, then the rest one after another on all threads (#146).

## [0.9.1] - 2026-12-23

### Added

- `parallel::Disjoint::claims_by(batch)`: `claims` in batches of a length the caller chooses from each start, such as by the sets' work, so large neighbours are claimed apart and small sets still share a batch (aai-institute/approx-chol#629).

### Fixed

- A `log::Sink` may use rayon; it could deadlock the call it logs. It still gets each line once, in the same order, before the call returns. Other threads no longer wait for a slow sink: their lines queue up for the thread that writes. So a line, or a sink's panic, may come on another thread than the one that reported the line, and a row may open before its scope's line (#138).
- A `log::Sink` that panics on a scope's opening or closing line still gets the lines of the scopes beside it.

## [0.9.0] - 2026-12-23

### Added

- `pack::ParallelPacks` runs several packs of a block at once, each on scratch of its own. Behind `pack` and `rayon`.

### Changed

- **Breaking:** the `pyo3` feature takes pyo3 0.30, which drops Python 3.8. An extension module moves to pyo3 0.30 with it.
- `by_packs` is up to 1.7× faster on blocks of 10,000 rows and more, and copies faer, ndarray and nalgebra matrices without a staging column.
- More blocks run in place: `ColumnMajor` data of one row or one column, library matrices laid out as a pack, and a lone contiguous column of an nalgebra matrix. A kernel that fails there may leave the block partly changed.

### Removed

- **Breaking:** `Layout`, `MatrixMut::layout_mut` and `MatrixMut::column_mut`. Delete both methods from a `MatrixMut` of your own; its columns are then copied. To run in place, pass a `PackMut`, `ColumnMajor`, `Columns` or a library's view instead.

### Fixed

- A `Listen::progress`, or a closure given to `Tally::on_progress`, may use rayon; it could deadlock the call it hears. Other threads no longer wait for it: what they count while it runs, it hears next as one count, so it hears fewer of them, but always the last (#132).

## [0.8.1] - 2026-12-22

### Fixed

- A child forked after its process used rayon's global pool through `parallel` runs on the calling thread, as on a pool of one; `isolated` still starts its own. It hung at the first split, as the pool's threads are not copied (aai-institute/approx-chol#630).

## [0.8.0] - 2026-12-22

### Added

- `Level` (`Warn`, `Info`, `Debug`, `Trace`): how fine a scope or event is. `Reports::level()` places a scope, `Info` by default; `Nests::event_level` places an inner call's events in the outer vocabulary (#91).
- `Scope::converge(tol)`, whose `Target` takes each error estimate (`estimate(e)`), and `Listen::converge(Convergence)`: how close an iterative scope is to its tolerance. Unlike progress it does not add up across scopes, and it may go back (#91).
- `Scope::count(total, "unit")`: a scope's one count, its total stated as it opens, or `None` where it is unknown; debug builds panic on a second one. Its `Work` counts: `advance(by)`, `complete()`, and `within(part, body)`, a part that is one unit. `Progress` carries the unit (#91).
- `Work::part(units)`: a `Part` of a count worth many of its units, which fills as its own work goes: by the count of the scope it runs in (`within`), or by steps of its own (`count`). A count above 2047 is heard a few thousand times at most, not at every `advance`, and to its last unit as its scope ends (#91).
- `Scope::warn`, `info`, `debug` and `trace`: an event at that level (#91).
- `Listen::hears(level)`: whether a listener hears events at `level`, asked before an event is built, `false` by default; `Scope::hears(level)` asks the call's listeners (#91).
- `log::Log`: a listener that writes a call as lines a person reads top to bottom, the library's own wording (`Display`) laid out by depth with each scope's time, into a `log::Sink`. A worker thread's scopes are held and written whole. With `bars` on, each open scope the threshold reaches has a row, which the sink hears open, change as the scope itself counts or converges, and close (#91).
- Feature `tracing`: `log::Spans`, a listener that reports a call as `tracing` spans and events under a target, at their levels (#91).
- Python: `logged(py, logger, timeout, work)` runs work under a `Limits` and a signal, its log going to a Python logger at its level, its open scopes drawn as tqdm rows on a console, and `logged_here` on the calling thread, for work too short to be worth a thread of its own (#91).
- Python: `name_trace_level(py)` names level 5 `TRACE`, for a library's module to call as it is imported (#91).
- `log::Bytes` and `log::Seconds`: a byte count and a duration as a log line words them (#91).
- `Interruption` implements `Display`, naming its cause: "a signal", "its deadline", "the caller", "the rule …" (#91).
- `parallel::Partition::heap_bytes()`: the bytes a partition holds on the heap (#91).
- `Scope::nest_inline(|control| ..)`: as `nest`, for an inner call that is the scope's own work. Its root opens no scope; what it counts, converges on and reports is the scope's, and the scopes inside it open there (#91).
- The guides are part of the API documentation, in the `guide` module: a how-to page per goal, and pages that explain. Their examples compile and run as doctests.
- Guides to parallelising a loop and to running a kernel on packs of columns, a page on why results do not depend on the threads, and an example and a table of features on the crate's front page.

### Changed

- **Breaking:** `Scope::progress(done, total)` and `Scope::advance(by, total)` are gone: `let steps = scope.count(total, "steps")` states the total once, `None` if unknown, and `steps.advance(by)` counts. Both take `usize`, not `u64`; a total can no longer change while a scope counts, nor a count go back (#91).
- **Breaking:** `Progress` has the count's `unit` (#91).
- **Breaking:** `try_run` returns the body's own `Result<R, E>`, not `Result<Outcome<R>, E>`: an interruption comes back as the error the body returned, which `Interrupting::interruption()` still finds. A caller that wrote `try_run(..)?.into_result()?` writes `try_run(..)?`; `run` and `run_fallible` return an `Outcome` as before, which the compiler now warns of when it is dropped (#91).
- **Breaking:** `Scope::event` takes the event's level, `scope.event(Level::Debug, || ..)`, and `Listen::event` hears it, `fn event(&self, level: Level, event: &S::Event)`. A listener that takes events now says which levels, and hears none unless it does: one written for 0.7 adds `fn hears(&self, _: Level) -> bool { true }` (#91).
- **Breaking:** `Scope::within_as` is `Scope::nest_as`: it starts a nested call, as `nest` does (#91).
- **Breaking:** the trait `Within` is `Nests`: `impl Nests<Inner> for Outer` is what the `nest` methods ask for, while `within` stays in the scope's own vocabulary (#91).
- **Breaking:** `Nests::event` returns the outer vocabulary's event, not an `Option` of one: a mapping no longer drops an inner event. `Nests::event_level` gives an inner call's events another level (#91).

### Removed

- **Breaking:** `ProgressCallback`. A Python call logs through `logged` instead, its rows drawn by tqdm; a Rust caller polls a `Tally` (#91).

### Fixed

- Python: `interruptible` and `interruptible_with` wait for the work's thread without the GIL. They hung where that thread needed it as it ended, for a thread-local's cleanup or after a panic in `on_wake`.
- Python: `interruptible` and `interruptible_with` work in a forked child whose parent called them before. On macOS the child died of SIGTRAP (#117).
- Python: a panic that a signal handler raises, as one calling a Rust extension can, interrupts the work of `interruptible` and `interruptible_with` and resumes once it ends. The call hung if the work ran until interrupted.

## [0.7.3] - 2026-12-17

### Added

- `Tally`: one count over a call, its own progress or the summed progress of the scopes a predicate picks, against a total it may state up front. It hands each count that moved to a closure on the thread that reports it (`on_progress`), or, without one (`Polled`), answers `poll()`; a tally with a closure has no `poll`. A Rust caller gets one progress bar without writing a `Listen` impl (#89).
- `Control::listening(&listener)`: a control that is heard and never interrupted, for `Control::new(&(), &listener)` (#89).
- `ProgressCallback::from_tally(callback, tally)`: hands a library's own tally to a Python callable (#89).

### Changed

- `ProgressCallback` polls a `Tally`; what it hands Python is unchanged (#89).

### Fixed

- A reused `ProgressCallback` hears each call alone. A summing one added the last call's counts to the next call's, and a report that overlapped the next call's start could hand over the last call's numbers, numbers the new call never reported, or panic. If calls overlap, only the latest is heard (#88).

## [0.7.2] - 2026-12-16

### Added

- `ProgressCallback::with_total(total)`: reports `total` as the total, whatever the scopes state, so a caller that knows the work in all keeps the total from growing as later stages start (#85, #87).

### Fixed

- `ProgressCallback::report` no longer hands Python the same `(done, total)` twice in one call: a scope that restated its progress, or completed where it had reported, called it again with the same numbers. It still calls nothing before a scope reports, and a reused callback hears each call (#85, #87).

## [0.7.1] - 2026-12-16

### Added

- `pack::pack_scratch`: what `by_packs` takes for one pack of `rows` and `width` columns, without the block, built on the rule that routes it (#83).

### Changed

- `by_packs` copies a `Layout::Pack` wider than `max_width` in row chunks, straight into each pack and back, where it copied column by column through a staging column; its scratch has no staging column then (#83).
- A pack's spare columns are zeroed only after the first pack, which comes in as `make_with` made it (#83).

### Fixed

- Zero cells ask no alignment: a one-column `ColumnMajor` or `Columns` applies on an unaligned empty stack, and `scratch_bound` for zero rows asks nothing of its own. A block of no rows, in any layout, runs no kernel and takes no scratch from `by_packs`, `scratch_for`, `pack_scratch` and `scratch_bound` (#83).

## [0.7.0] - 2026-12-16

### Added

- `pack`, behind the `pack` feature: blocks of columns from any matrix library, run by a kernel in packs. `MatrixMut` is a block in any layout (slices, rows of `[T; K]`, `ColumnMajor`, `Columns`, and faer, ndarray and nalgebra matrices behind the `faer`, `ndarray` and `nalgebra` features), and says through `layout_mut` whether it is one pack, column slices or opaque; `Pack` and `PackMut` are interleaved columns, which `with_width!` hands a kernel as rows of `[T; K]` for the widths it lists (`1..=8` by default); `by_packs` runs a kernel on any block, where it is when it is a pack and copied in and out otherwise, split as a `Packing` says (`exact`, `padded` or `even`, up to a width the caller picks, 8 by default), and `scratch_for` and `scratch_bound` size its stack. Moved from approx-chol (#80).
- `pack::assert_columns_alone`, behind `testing`: an apply on `k` columns gives each column the bits it gets alone (#80).

### Changed

- The minimum Rust is 1.88; the `nalgebra` feature needs 1.90, as nalgebra 0.35 does.

## [0.6.1] - 2026-12-16

### Fixed

- `interruptible` and `interruptible_with` resume a panic of their `work` on the caller; they waited forever for it to finish. A panic in `on_wake` interrupts `work` before it resumes; it waited on a `work` that runs until interrupted (#74).

## [0.6.0] - 2026-12-14

### Added

- `Interrupt`, what may interrupt a call at its safe points: `Flag`, `Deadline`, `()` and pairs (#10).
- `Listen`, what hears a call and can never interrupt it, and `Control`, the two handed to a call together; `Control::default()` does neither (#10).
- `Timings` (the time spent per scope name), `Collect` (the events a closure picks) and `Rule` (a listener that interrupts on an event it decides on, passed as both halves of a `Control`) (#10).
- `Reports::name`, each scope's name, which `Closed::name` carries to a listener (#10).

### Changed

- **Breaking:** `Observer` is split into `Interrupt` and `Listen`; an instrumented call takes a `Control<'_, S>` in place of `&dyn Observer<S>`, and `Limits` is an `Interrupt`, `ProgressCallback` a `Listen`; the Python exceptions an interruption raises say "interrupted" where they said "stopped" (#10).
- **Breaking:** `run`, `try_run` and `run_fallible` take the call's root scope, so every call is named and its root is opened through `Listen::open` like any other scope (#10).
- **Breaking:** `Scope::nest` takes only the inner call's body and hands it a `Control`; the inner call's root, read through `Within`, is the scope it opens in the outer tree, so one nest may run several inner calls. `Scope::within_as` takes the inner root in place of an outer scope (#10).
- An error that carries an interruption ends the call as `Outcome::Interrupted` with that reason, under `try_run`, `run` and `run_fallible` alike, and its root closes `Ended::Interrupted`: an inner call's own interruption carried out with `?` included, which `try_run` returned as an error (#10).
- **Breaking:** renamed for an end imposed from outside, so a solver's own *stop* keeps its name: `Stop` is `Interruption`, `Outcome::Stopped` is `Outcome::Interrupted`, `Ended::Stopped` is `Ended::Interrupted`, `Stopping` is `Interrupting` with `interruption()`, and `Interrupted<E>` is `Halt<E>` with `Halt::Interruption` (#10).
- **Breaking:** safe code in other crates can no longer call `I::from_usize` through a `ListedIndex` bound; convert to a concrete index type with `TryFrom`.
- `Schedule::map` and `Schedule::map_init` reach `f` without a load through a reference on every item.

### Removed

- **Breaking:** `Scope::under`: a numerical stop rule belongs to the solver, and a caller's rule interrupts the whole call through `Rule` (#10).
- **Breaking:** `Reports` for `Infallible`: a call needs a root to be named; a check-only library names its one scope (#10).
- **Breaking:** the inherent `Flag::check` and `Deadline::check`; `Interrupt::check` replaces them (#10).
- **Breaking:** `Nest`: `Scope::nest` hands its body a `Control` (#10).

### Fixed

- Under `Threads::Count(n)`, `Schedule::map` and `Schedule::map_init` run as many tasks at once as rayon's halving can cut within `n`, each under its share of `n`: the halving had stopped at fewer where `n` doesn't divide the length (two of four for 2441 items) and, below twice the count, gave its tasks more than their share.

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

[Unreleased]: https://github.com/aai-institute/inflight/compare/v0.9.5...HEAD
[0.9.5]: https://github.com/aai-institute/inflight/compare/v0.9.4...v0.9.5
[0.9.4]: https://github.com/aai-institute/inflight/compare/v0.9.3...v0.9.4
[0.9.3]: https://github.com/aai-institute/inflight/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/aai-institute/inflight/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/aai-institute/inflight/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/aai-institute/inflight/compare/v0.8.1...v0.9.0
[0.8.1]: https://github.com/aai-institute/inflight/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/aai-institute/inflight/compare/v0.7.3...v0.8.0
[0.7.3]: https://github.com/aai-institute/inflight/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/aai-institute/inflight/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/aai-institute/inflight/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/aai-institute/inflight/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/aai-institute/inflight/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/aai-institute/inflight/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/aai-institute/inflight/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/aai-institute/inflight/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/aai-institute/inflight/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/aai-institute/inflight/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/aai-institute/inflight/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/aai-institute/inflight/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/aai-institute/inflight/releases/tag/v0.1.0
