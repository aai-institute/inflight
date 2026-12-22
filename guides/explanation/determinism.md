# Why results do not depend on the threads

A solver that gives slightly different digits on each machine is hard to test and hard to debug: a changed result may be a bug, or only a different core count. inflight's parallel loops are built so that the thread count changes how long a call takes, and not what it returns. This page explains where the differences come from, how the loops avoid them, and which part of the promise is yours to keep.

## Where the differences come from

Floating-point addition rounds, so the order of a sum is part of its result:

```rust
assert_ne!((0.1 + 0.2) + 0.3, 0.1 + (0.2 + 0.3));
```

The usual parallel sum gives each thread a share of the input and adds up the shares. Four threads then group the terms differently from eight, and the last digits differ. With work stealing it is worse: the shares follow the timing, so two runs on one machine can differ.

## A tree fixed by the input

[`fold_tree`](crate::parallel::Threads::fold_tree) separates two questions that the usual sum mixes: how the terms are grouped, and who computes each group. The grouping is a binary tree whose shape follows from the number of items alone. The threads only decide which subtrees run at the same time. A subtree gives the same bits wherever it runs, so the total does too.

One item per term would make the tree expensive, so [`Blocks`](crate::parallel::Blocks) makes an item of many terms, summed serially. The block length therefore shapes the result as the item count does. It is a constant of your algorithm: change it and the last digits may move, once, for everyone. Derive it from the thread count, and the promise is gone.

## Cuts that may move

Not every loop needs a fixed shape. In [`for_each_chunk`](crate::parallel::Threads::for_each_chunk) each entry depends only on its own inputs, so where the input is cut cannot show. inflight then lets the cuts follow the pool, which spreads the work better.

This is why a value *per chunk* is a trap. `for_each_chunk` and [`map_chunks`](crate::parallel::Threads::map_chunks) make a different number of chunks on another pool. Joining the chunks' lists of results in order is safe. Adding up their sums is not.

Failure follows the same thinking. When several items fail at once, the first to finish would be a matter of timing, so [`try_for_each_item`](crate::parallel::Threads::try_for_each_item) returns the error of the first failing item in input order, as the serial loop would.

## The same idea across columns

A kernel that solves eight right-hand sides at once raises the same question in another direction: does a column's result depend on its neighbours? The [`pack`](crate::pack) module moves columns into packs and never mixes them. If the kernel also keeps them apart, and its arithmetic is the same at every width, a column gets the bits it would get alone, in any layout and any pack.

The second condition is easy to miss. A kernel that uses a fused multiply-add at width 8 and a separate multiply and add at width 1 rounds differently, though it never mixes columns.

## What stays yours

inflight fixes the grouping and the order of results. It cannot see inside your closures. The promise holds as long as:

- an entry's result does not depend on where a chunk starts or ends,
- a leaf or an item reads nothing that another one writes,
- no length or tolerance is derived from the thread count.

[`assert_pool_independent`](crate::parallel::testing::assert_pool_independent) and [`assert_columns_alone`](crate::pack::assert_columns_alone) test this. They compare runs, so they can catch a broken promise but not prove a kept one: a dependence on timing may not show in the runs they make.

## What is not promised

- **The order of reports.** Events from several threads interleave as they happen.
- **Where an interruption lands.** A deadline or a Ctrl-C arrives at some moment, and which blocks are done by then depends on timing. Only a completed call has a reproducible result.
- **The same bits on every machine.** Another processor, compiler or maths library may round differently within a leaf. The promise is about threads and packs, with everything else the same.
