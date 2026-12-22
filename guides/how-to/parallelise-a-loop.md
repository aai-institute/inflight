# Parallelise a loop without changing its result

This guide takes a serial loop to one that gives the same bits at any thread count. It needs the `rayon` feature. [Why results do not depend on the threads](crate::guide::explanation::determinism) has the reasons behind the steps.

## 1. Take a thread budget

Give the function a [`Threads`](crate::parallel::Threads) parameter and leave the choice to the caller: `Threads::All` for the whole rayon pool, `Threads::Count(n)` for at most `n` threads, `Threads::ONE` for the calling thread alone. Every loop below is a method on it.

## 2. Pick the loop by what it computes

| Your loop | Use |
|---|---|
| computes each output entry from its own inputs | [`for_each_chunk`](crate::parallel::Threads::for_each_chunk) |
| sums, or combines items in any other way | [`fold_tree`](crate::parallel::Threads::fold_tree) over [`Blocks`](crate::parallel::Blocks) |
| may fail, or must stay interruptible | [`try_for_each_item`](crate::parallel::Threads::try_for_each_item) |
| writes to sets of indices known up front | [`Disjoint`](crate::parallel::Disjoint) |
| learns how much it writes only by computing it | [`places`](crate::parallel::Threads::places) |

### Independent entries

Pass the slices the loop walks together as a tuple. They are cut at the same places, and each task gets its own part:

```rust
use inflight::parallel::Threads;

/// `y += a * x`
pub fn axpy(a: f64, x: &[f64], y: &mut [f64], threads: Threads) {
    const GRAIN: usize = 4096;                    // the fewest entries worth a task
    threads.for_each_chunk((x, y), GRAIN, |_start, (x, y)| {
        for (x, y) in x.iter().zip(y) {
            *y += a * x;
        }
    });
}
# let x: Vec<f64> = (0..10_000).map(f64::from).collect();
# let mut y = vec![1.0; 10_000];
# axpy(2.0, &x, &mut y, Threads::All);
# assert!(x.iter().zip(&y).all(|(x, y)| *y == 1.0 + 2.0 * x));
```

`_start` is the chunk's first index in the whole input, for a loop that needs positions. The cuts move with the pool, so never compute one value per chunk here: that is a sum, and takes the next form.

### Sums

Cut the input into blocks of a fixed length, sum each block serially, and let `fold_tree` combine them:

```rust
use inflight::parallel::{Blocks, Threads};

pub fn dot(x: &[f64], y: &[f64], threads: Threads) -> f64 {
    const BLOCK: usize = 4096;                    // part of the result: another length, other bits
    threads.fold_tree(
        Blocks::new((x, y), BLOCK),
        |(_start, (x, y))| x.iter().zip(y).map(|(x, y)| x * y).sum::<f64>(),
        |left, right| left + right,
    )
}
# assert_eq!(dot(&[1.0; 10_000], &[2.0; 10_000], Threads::All), 20_000.0);
# assert_eq!(dot(&[], &[], Threads::All), 0.0);
```

Make `BLOCK` a constant. Never derive it from the thread count.

### Loops that stay interruptible

Check the call's scope once per block, and return what the check returns:

```rust
use inflight::parallel::{Blocks, Threads};
use inflight::{run, Control, Outcome, Reports};

pub struct Halving;

impl Reports for Halving {
    type Event = std::convert::Infallible;
    fn name(&self) -> &'static str {
        "halving"
    }
}

pub fn halve(x: &mut [f64], threads: Threads, control: Control<'_, Halving>) -> Outcome<()> {
    run(control, Halving, |call| {
        threads.try_for_each_item(Blocks::new(x, 4096), |_, (_start, block)| {
            call.check()?;                        // a safe point: this block is untouched
            block.iter_mut().for_each(|v| *v /= 2.0);
            Ok(())
        })
    })
}
# let mut x = vec![1.0; 10_000];
# assert_eq!(halve(&mut x, Threads::All, Control::default()), Outcome::Completed(()));
# assert!(x.iter().all(|&v| v == 0.5));
# let flag = inflight::Flag::new();
# flag.raise(inflight::Interruption::Requested);
# let stopped = halve(&mut x, Threads::All, Control::new(&flag, &()));
# assert!(matches!(stopped, Outcome::Interrupted { .. }));
# assert!(x.iter().all(|&v| v == 0.5));
```

An interrupted call leaves some blocks halved and others not. If your caller must not see that, work on a copy or say so in your documentation.

## 3. Test it on several pools

Turn on the `testing` feature in your `[dev-dependencies]`. [`assert_pool_independent`](crate::parallel::testing::assert_pool_independent) runs a closure in pools of several sizes and compares the results. Return bit patterns, not floats:

```rust
# use inflight::parallel::{Blocks, Threads};
# fn dot(x: &[f64], y: &[f64], threads: Threads) -> f64 {
#     threads.fold_tree(
#         Blocks::new((x, y), 4096),
#         |(_, (x, y))| x.iter().zip(y).map(|(x, y)| x * y).sum::<f64>(),
#         |left, right| left + right,
#     )
# }
use inflight::parallel::testing::assert_pool_independent;

let x: Vec<f64> = (1..=100_000).map(|i| 1.0 / f64::from(i)).collect();
assert_pool_independent(|| dot(&x, &x, Threads::All).to_bits());
```

Use an input of many blocks, or nothing is split and the test shows nothing.
