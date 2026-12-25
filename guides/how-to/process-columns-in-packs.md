# Run a kernel on columns from any matrix library

This guide writes one kernel that handles several columns at once, and gives it an entry point that takes a slice, column-major data or a matrix of `faer`, `ndarray` or `nalgebra`. It needs the `pack` feature, and `dyn-stack` 0.13 among your own dependencies for the scratch memory.

The example solves `L x = b` for a lower bidiagonal `L` with ones on its diagonal and `lower[i]` left of the diagonal in row `i`.

## 1. Write the kernel on rows of `K` columns

A pack holds its columns interleaved, so a row is a `[f64; K]`. Keep the columns apart: entry `c` of a row may only use entry `c` of other rows.

```rust
fn kernel<const K: usize>(lower: &[f64], x: &mut [[f64; K]]) {
    for i in 1..x.len() {
        let above = x[i - 1];
        for c in 0..K {
            x[i][c] -= lower[i] * above[c];
        }
    }
}
# let mut x = [[1.0, 2.0], [1.0, 2.0]];
# kernel(&[0.0, 0.5], &mut x);
# assert_eq!(x, [[1.0, 2.0], [0.5, 1.0]]);
```

## 2. Take any block of columns

Accept a [`MatrixMut`](crate::pack::MatrixMut). [`scratch_for`](crate::pack::scratch_for) says how much memory the copies need, [`by_packs`](crate::pack::by_packs) hands your kernel one pack after another, and [`with_width!`](crate::with_width) turns a pack's width into the constant `K`:

```rust
# fn kernel<const K: usize>(lower: &[f64], x: &mut [[f64; K]]) {
#     for i in 1..x.len() {
#         let above = x[i - 1];
#         for c in 0..K { x[i][c] -= lower[i] * above[c]; }
#     }
# }
use dyn_stack::{MemBuffer, MemStack, StackReq};
use inflight::pack::{by_packs, scratch_for, with_width, MatrixMut, Packing};
use std::convert::Infallible;

pub fn solve<M: MatrixMut<f64> + ?Sized>(lower: &[f64], block: &mut M) {
    assert_eq!(lower.len(), block.rows());
    let packing = Packing::exact();
    let scratch = scratch_for(block, packing, |_width| StackReq::EMPTY);  // the kernel needs none
    let mut buffer = MemBuffer::new(scratch);
    let Ok(()) = by_packs(block, packing, MemStack::new(&mut buffer), |pack, _stack| {
        with_width!(pack.width(), K => kernel(lower, pack.into_rows::<K>()));
        Ok::<_, Infallible>(())
    });
}

// The same call for each layout:
use inflight::pack::{ColumnMajor, Columns};

let lower = [0.0, 0.5, 0.5];

let mut one = vec![1.0, 1.0, 1.0];                                 // a slice is one column
solve(&lower, &mut one);
assert_eq!(one, [1.0, 0.5, 0.75]);

let mut rows = vec![[1.0, 2.0], [1.0, 2.0], [1.0, 2.0]];           // rows of two columns
solve(&lower, &mut rows);
assert_eq!(rows, [[1.0, 2.0], [0.5, 1.0], [0.75, 1.5]]);

let mut data = vec![1.0, 1.0, 1.0, 2.0, 2.0, 2.0];                 // column-major
solve(&lower, &mut ColumnMajor::new(&mut data, 3)?);
assert_eq!(data, [1.0, 0.5, 0.75, 2.0, 1.0, 1.5]);

let mut columns = [vec![1.0, 1.0, 1.0], vec![2.0, 2.0, 2.0]];      // a slice per column
solve(&lower, &mut Columns::new(&mut columns)?);
assert_eq!(columns[1], [2.0, 1.0, 1.5]);
# Ok::<(), inflight::pack::LayoutError>(())
```

With the `faer`, `ndarray` or `nalgebra` feature, pass that library's matrix in the same way.

- **To solve repeatedly without allocating,** take the `MemStack` from your caller and publish the size it needs. [`scratch_bound`](crate::pack::scratch_bound) gives one that fits every layout.
- **For a kernel that can fail,** return its error in place of `Infallible`. The packs before the failing one are written back, and the later ones are left as they were.

## 3. Pick the widths

[`Packing`](crate::pack::Packing) decides how the columns are split. Packs are at most 8 wide unless you say otherwise.

| Your kernel | Use |
|---|---|
| has no preference | [`Packing::exact()`](crate::pack::Packing::exact), full packs and then the rest |
| is slow at narrow widths | [`Packing::even()`](crate::pack::Packing::even), packs as even as the count allows |
| is much faster at the full width than one below it | [`Packing::padded()`](crate::pack::Packing::padded), which fills up a rest that is one column short |
| is compiled for other widths | [`.up_to(max)`](crate::pack::Packing::up_to), and list every width up to `max` in `with_width!` |

## 4. Run packs at once

A kernel that cannot use several threads itself leaves the others idle while its packs run one after another. With the `rayon` feature, [`ParallelPacks`](crate::pack::ParallelPacks) runs several packs at once, each on scratch of its own. It holds the packing, the threads to spend and what the kernel takes, so that the stack it asks for is the one it runs on:

```rust
# fn kernel<const K: usize>(lower: &[f64], x: &mut [[f64; K]]) {
#     for i in 1..x.len() {
#         let above = x[i - 1];
#         for c in 0..K { x[i][c] -= lower[i] * above[c]; }
#     }
# }
use dyn_stack::{MemBuffer, MemStack, StackReq};
use inflight::pack::{with_width, MatrixMut, Packing, ParallelPacks};
use inflight::parallel::Threads;

pub fn solve<M: MatrixMut<f64> + ?Sized>(lower: &[f64], block: &mut M, threads: Threads) {
    assert_eq!(lower.len(), block.rows());
    // The kernel needs no scratch, whatever the width and its threads.
    let packs = ParallelPacks::new(Packing::exact(), threads, |_width, _threads| StackReq::EMPTY);
    let mut buffer = MemBuffer::new(packs.scratch_for(block));
    packs.run(block, MemStack::new(&mut buffer), |pack, _threads, _stack| {
        with_width!(pack.width(), K => kernel(lower, pack.into_rows::<K>()));
    });
}
# let mut rows = vec![[1.0; 20]; 3];
# solve(&[0.0, 0.5, 0.5], &mut rows, Threads::All);
# assert_eq!(rows, [[1.0; 20], [0.5; 20], [0.75; 20]]);
```

The columns get the same bits as with `by_packs`, if your kernel's result depends on neither its threads, nor how much scratch it is left, nor the order of the packs. You decide when it pays: waking other threads costs some microseconds, so ask for [`.with_max_packs(1)`](crate::pack::ParallelPacks::with_max_packs) when a block is small.

- **For a kernel that can use threads itself,** pass on the budget it is told: its share while packs run at once, all of it while they run in turn. Where the last packs are too few to keep every thread busy, [`.with_first_packs(n)`](crate::pack::ParallelPacks::with_first_packs) runs only the first `n` at once, and the rest after them on all of it.
- **For a matrix type of your own,** the packs run in turn. To run them at once, pass its data as one of the blocks above.
- **For a kernel that can fail,** use `by_packs`: this one has no error to return.

## 5. Test that columns do not mix

With the `testing` feature, [`assert_columns_alone`](crate::pack::assert_columns_alone) checks that each column of a pack gets the bits it would get alone. It applies an operator from one pack to another, so an in-place kernel copies its input first:

```rust
# fn kernel<const K: usize>(lower: &[f64], x: &mut [[f64; K]]) {
#     for i in 1..x.len() {
#         let above = x[i - 1];
#         for c in 0..K { x[i][c] -= lower[i] * above[c]; }
#     }
# }
use dyn_stack::StackReq;
use inflight::pack::{assert_columns_alone, with_width};
use std::convert::Infallible;

let lower = [0.0, 0.5, 0.25, 0.125];
for width in 1..=8 {
    assert_columns_alone(width, 4, 4, |_width| StackReq::EMPTY, |b, x, _stack| {
        with_width!(b.width(), K => {
            let x = x.into_rows::<K>();
            x.copy_from_slice(b.as_rows::<K>());
            kernel(&lower, x);
        });
        Ok::<_, Infallible>(())
    });
}
```
