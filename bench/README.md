# inflight-bench

Times inflight's parallel loops at a base commit against the working tree, to judge a change to a
loop by the loops themselves. Never published; the library's build never sees it.

```sh
cd bench
cargo run --release -- base=main            # every configuration, a minute or more
cargo run --release -- base=HEAD~1 loops=fold_tree pools=1 rounds=8
```

The grid: `for_each_chunk`, `map_chunks`, `fold_tree` and `places`, on 1M and 16M items (not
powers of two, so `fold_tree`'s splits are not all even), in pools
of one thread, a third of the cores and all of them, under the budgets `All` and `Count(3)`.
`sizes=`, `pools=`, `budgets=` and `loops=` narrow it; `samples=`, `warmup=`, `sample_us=` and
`rounds=` set the samples and rounds. `compare` first prints its plan, as `target/compare.log`
starts: every argument as it takes effect, the configurations, the level and the fewest rounds.

## How it measures

- **One binary.** `compare` unpacks the base commit into `target/base`, renames its package
  `inflight-base`, and builds `pair/`, which expands the loops of [`src/lib.rs`](src/lib.rs) once
  per version in one crate and one codegen unit, so both are optimized alike.
- **Alternating calls.** Per configuration, the versions take turns on the same pool and data,
  the order flipped every pair, so load from other jobs falls on both alike. A sample repeats a
  call as many times as the warmup's fastest call needs to last at least `sample_us`, and reports
  the time per call.
- **A process per round.** Where a process places each version's code moves its time: two copies
  of identical code in one binary differed by up to ±2.5% at one thread (`places`, 16M), with a
  sign that changed from process to process (#37). Separate rounds count that variation.
- **The verdict.** Each round compares the versions by the median of its paired samples' ratios;
  the ratio of their fastest samples is reported beside it. Over the rounds, a Hodges–Lehmann
  estimate of candidate over base and its signed-rank interval. The intervals hold the plan's
  `level` over the whole grid (each at `level` over the number of configurations), so a run on
  identical source flags anything at all at most that often; a configuration is flagged
  `slower` or `faster` when its interval leaves out 1 and the estimate is at least `effect` away
  from it. `compare` refuses fewer rounds than that level needs, the plan's `fewest`, unless
  it is one: `rounds=1` is a smoke run, each configuration's times and results and no verdict.
- **Results.** After a configuration's samples, one untimed call of each version writes into
  zeroed outputs of its own, and the pair compares the two whole results bit for bit; the report
  says whether they were the `same` in every round. `fold_tree` halves each left subtree's total
  before adding the right's, so its result changes with the shape of its tree. Under `All`, whose
  cut is adaptive, `map_chunks` is compared by its chunks' total alone. A result that changes
  from one call to the next of one version shows only if it changes that last call.

Each round's raw samples go to `target/compare.log`, with the machine's load.

CI lints and tests this crate, checks its dependencies with `cargo deny`, and fails when a smoke
run of a pull request against itself does not build or run: every loop, pool shape and budget on
100 000 items. The same smoke run against the pull request's base never fails the job, as the
base can't build when a pull request changes a timed loop's signature.

## What it can see

On a 12-core machine at load 10–20, the full grid at 12 rounds: identical source flagged 0 of 48
configurations in each of 4 runs. A slowdown of 3–4% planted in every leaf of `fold_tree` (1M
items, one thread) was flagged there in each of 4 runs under both budgets; at 4 and 12 threads,
whose intervals are 5–10% wide, in at most 1 of 8 configurations. A run took 73–103 s.
