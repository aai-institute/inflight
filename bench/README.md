# inflight-bench

Times inflight's parallel loops at a base commit against the working tree, to judge a change to a
loop by the loops themselves. Never published; the library's build never sees it.

```sh
cd bench
cargo run --release -- base=main            # every configuration, 10 rounds, about a minute
cargo run --release -- base=HEAD~1 rounds=20 loops=fold_tree pools=1
```

The grid: `for_each_chunk`, `map_chunks`, `fold_tree` and `places`, on 1M and 16M items (not
powers of two, so `fold_tree`'s splits are not all even), in pools
of one thread, a third of the cores and all of them, under the budgets `All` and `Count(3)`.
`sizes=`, `pools=`, `budgets=` and `loops=` narrow it; `samples=` (20), `warmup=` (3) and
`sample_us=` (1000) set each configuration's samples.

## How it measures

- **One binary.** `compare` unpacks the base commit into `target/base`, renames its package
  `inflight-base`, and builds `pair/`, which expands the loops of [`src/lib.rs`](src/lib.rs) once
  per version in one crate and one codegen unit, so both are optimized alike.
- **Alternating calls.** Per configuration, the versions take turns on the same pool and data,
  the order flipped every pair, so load from other jobs falls on both alike. A sample repeats a
  call until it lasts at least `sample_us`, and reports the time per call.
- **A process per round.** Where a process places each version's code moves its time by up to a
  few percent at one thread, with a sign that changes from process to process; separate rounds
  count that variation.
- **The verdict.** Each round compares the versions by their fastest sample, which load can only
  slow. Over the rounds, a Hodges–Lehmann estimate of candidate over base and its 99% signed-rank
  interval; a configuration is flagged `slower` or `faster` when the interval leaves out 1.
- **Results.** After a configuration's samples, one untimed call of each version writes into
  zeroed outputs of its own, and the pair compares the two whole results bit for bit; the report
  says whether they were the `same` in every round. `fold_tree` halves each left subtree's total
  before adding the right's, so its result changes with the shape of its tree. Under `All`, whose
  cut is adaptive, `map_chunks` is compared by its chunks' total alone. A result that changes
  from one call to the next of one version shows only if it changes that last call.

Each round's raw samples go to `target/compare.log`, with the machine's load.

CI lints this crate and checks its dependencies with `cargo deny`, and fails when a `compare` of
a pull request against itself does not build or run. A short `compare` against the pull
request's base is a smoke test: neither a flag, differing results nor a failed run fails the
job, as the base can't build when a pull request changes a timed loop's signature.
