//! Several of a block's packs at once: the stack and the packs with their columns halved together
//! until each task has its own, which it runs one after another as [`by_packs`] does.

use std::convert::Infallible;
use std::num::NonZeroUsize;
use std::ops::Range;

use dyn_stack::{MemStack, StackReq};

use super::{
    bound, by_packs, in_turn, laid_out, route, routed, scratch_bound, scratch_for, Columns, Held,
    Layout, MatrixMut, PackMut, Packing, Via,
};
use crate::parallel::{Pieces, Regions, Split as _, Threads};

/// Several of a block's packs at once, on a budget of threads: [`by_packs`] split over tasks.
///
/// It holds what sizing a stack and running on it must agree on: the packing, the budget, and what
/// the kernel takes, `scratch(width, threads)` for a pack of `width` on `threads`.
///
/// ```
/// # use inflight::pack::{ColumnMajor, Packing, ParallelPacks};
/// # use inflight::parallel::Threads;
/// # use dyn_stack::{MemBuffer, MemStack, StackReq};
/// let scratch = |_width, _threads| StackReq::EMPTY; // The kernel takes none.
/// let packs = ParallelPacks::new(Packing::exact(), Threads::All, scratch);
/// let mut data = vec![1.0; 3 * 20];
/// let mut block = ColumnMajor::new(&mut data, 3).unwrap();
/// let mut buffer = MemBuffer::new(packs.scratch_for(&mut block));
/// packs.run(&mut block, MemStack::new(&mut buffer), |pack, _threads, _stack| {
///     pack.into_flat().iter_mut().for_each(|v| *v *= 2.0);
/// });
/// assert_eq!(data, [2.0; 3 * 20]);
/// ```
#[derive(Clone, Copy, Debug)]
pub struct ParallelPacks<S> {
    packing: Packing,
    threads: Threads,
    max_packs: usize,
    /// The packs, of a block's first, that may run at once.
    first: usize,
    scratch: S,
}

impl<S: Fn(usize, Threads) -> StackReq> ParallelPacks<S> {
    /// A pack for every thread of the budget, as far as the packs go.
    ///
    /// [`Threads::tasks`] counts the current pool's threads: size and run in the same pool.
    pub fn new(packing: Packing, threads: Threads, scratch: S) -> Self {
        Self {
            packing,
            threads,
            max_packs: usize::MAX,
            first: usize::MAX,
            scratch,
        }
    }

    /// At most `packs` at once, each on an equal share of the budget: 1 runs them one after
    /// another. Panics at 0.
    #[must_use]
    pub fn with_max_packs(self, packs: usize) -> Self {
        assert!(packs > 0, "one pack runs at a time or more");
        Self {
            max_packs: packs,
            ..self
        }
    }

    /// Only a block's first `packs` at once, then the rest one after another, each on the whole
    /// budget: for a last round of too few packs to keep every thread busy. Fewer than 2 run them
    /// all one after another.
    #[must_use]
    pub fn with_first_packs(self, packs: usize) -> Self {
        Self {
            first: packs,
            ..self
        }
    }

    /// What [`run`](Self::run) takes from its stack to run as many of `block`'s packs at once as
    /// it may. [`scratch_for`] the block runs them all too, with fewer at once.
    pub fn scratch_for<T: Copy, M: MatrixMut<T> + ?Sized>(&self, block: &mut M) -> StackReq {
        let at_once = self.regions(&laid_out(block));
        scratch_for(block, self.packing, |width| {
            (self.scratch)(width, self.threads)
        })
        .or(at_once.map_or(StackReq::EMPTY, |(_, region, count, _)| region.array(count)))
    }

    /// [`scratch_for`](Self::scratch_for) any block of `rows` and at most `columns`, in any layout.
    pub fn scratch_bound<T>(&self, rows: usize, columns: usize) -> StackReq {
        let in_turn = |width| (self.scratch)(width, self.threads);
        let packs = self.share(self.packing.packs(columns).len());
        // Fewer columns may make fewer packs, each on more threads: every share, by its most packs.
        (2..=packs.map_or(0, |(count, _)| count))
            .filter_map(|packs| self.share(packs))
            .map(|(count, each)| {
                let kernel = |width| (self.scratch)(width, each);
                bound::<T>(rows, columns, self.packing, Via::Entries, kernel).array(count)
            })
            .fold(
                scratch_bound::<T>(rows, columns, self.packing, in_turn),
                StackReq::or,
            )
    }

    /// Runs `kernel` on every column of `block` as [`by_packs`] does, several packs at once, each
    /// told its share of the budget. They run one after another, each told all of it, if there are
    /// fewer than two, if `block` is of a type of your own, whose columns cannot be split, or if
    /// `stack` has no room for two.
    ///
    /// The columns get `by_packs`'s bits from a `kernel` whose result depends on neither its budget,
    /// nor the scratch left to it, nor the order of the packs.
    ///
    /// A `stack` smaller than [`scratch_for`](Self::scratch_for) says runs fewer at once, down to
    /// the function [`scratch_for`] the block; in turn, `kernel` gets what the copy leaves of it,
    /// unchecked. Fewer run at once too where the pool has fewer threads free: a `kernel` that
    /// waits for another pack's may wait for ever.
    pub fn run<T: Copy + Default + Send, M: MatrixMut<T> + ?Sized>(
        &self,
        block: &mut M,
        stack: &mut MemStack,
        kernel: impl Fn(PackMut<'_, T>, Threads, &mut MemStack) + Sync,
    ) {
        let kernel = &kernel;
        let told = |threads| {
            move |pack: PackMut<'_, T>, stack: &mut MemStack| {
                kernel(pack, threads, stack);
                Ok::<(), Infallible>(())
            }
        };
        let laid_out = laid_out(block);
        if let Some((via, region, count, each)) = self.regions(&laid_out) {
            let regions = Regions::fitting(stack, region, count);
            if regions.count() > 1 {
                let plan = self.packing.packs(laid_out.1);
                let kernels = (told(each), told(self.threads));
                return halved(laid_out, via, (plan, self.first), regions, stack, kernels);
            }
        }
        let Ok(()) = by_packs(block, self.packing, stack, told(self.threads));
    }

    /// How many of a block's `packs` run at once, and the budget each gets; `None` for fewer than
    /// two.
    fn share(&self, packs: usize) -> Option<(usize, Threads)> {
        let most = self.max_packs.min(self.first).min(packs);
        if most < 2 {
            return None; // The pool is asked only where two packs could share it.
        }
        let tasks = self.threads.tasks();
        let count = most.min(tasks);
        let each = NonZeroUsize::new(tasks / count)?;
        (count > 1).then_some((count, Threads::Count(each)))
    }

    /// How a block of these rows, columns and layout is copied, what each of its packs at once
    /// takes, how many there are and the budget each gets; `None` where they run in turn whatever
    /// the stack.
    fn regions<T>(
        &self,
        &(rows, columns, ref layout): &(usize, usize, Layout<'_, T>),
    ) -> Option<(Via, StackReq, usize, Threads)> {
        let (count, each) = self.share(self.packing.packs(columns).len())?;
        let via = route(layout, self.packing).filter(|&via| rows > 0 && via != Via::Staged)?;
        let kernel = |width| (self.scratch)(width, each);
        let region = routed::<T>(rows, columns, Some(via), self.packing, kernel);
        // Two that overflow, whose alignment is 0, fit no stack.
        (region.array(2).align_bytes() > 0).then_some((via, region, count, each))
    }
}

/// Runs `at_once` on the first packs of the plan, two or more, of a block of these rows, columns
/// and layout, on `regions` of `stack`, a task to each; then `after` on the rest in turn.
fn halved<T: Copy + Default + Send>(
    (rows, columns, layout): (usize, usize, Layout<'_, T>),
    via: Via,
    (plan, first): (
        impl DoubleEndedIterator<Item = (usize, usize)> + ExactSizeIterator + Clone + Sync,
        usize,
    ),
    regions: Regions,
    stack: &mut MemStack,
    (at_once, after): (
        impl Fn(PackMut<'_, T>, &mut MemStack) -> Result<(), Infallible> + Sync,
        impl Fn(PackMut<'_, T>, &mut MemStack) -> Result<(), Infallible>,
    ),
) {
    let first = first.min(plan.len());
    let ends = plan.clone().take(first).scan(0, |end, (_, filled)| {
        *end += filled;
        Some(*end)
    });
    let starts: Vec<usize> = std::iter::once(0).chain(ends).collect();
    let (mid, all) = (starts[first], 0..first);
    let rest = plan.clone().skip(first);
    // Each task carves in its own region, so it is the first to touch the memory.
    let run = |block: Held<'_, T, [T]>, packs: Range<usize>, stack: &mut MemStack| {
        let plan = plan.clone().skip(packs.start).take(packs.len());
        let Ok(()) = in_turn(block, via, rows, plan, stack, &at_once);
    };
    match layout {
        Layout::Strided(block) => {
            let (block, left) = block.split_at(mid);
            let packs = (Pieces::new(block, &starts), all);
            regions.run_parts(stack, packs, |(block, packs), stack| {
                run(Held::Strided(block.into_inner()), packs, stack);
            });
            if mid < columns {
                let left = Held::<T, [T]>::Strided(left);
                let Ok(()) = in_turn(left, via, rows, rest, stack, &after);
            }
        }
        Layout::Slices(block) => {
            let mut slices = block.all();
            let (slices, left) = slices.split_at_mut(mid);
            let packs = (Pieces::new(slices, &starts), all);
            regions.run_parts(stack, packs, |(slices, packs), stack| {
                let mut slices = Columns::new(slices.into_inner()).expect("slices of one length");
                run(Held::Slices(&mut slices), packs, stack);
            });
            if mid < columns {
                let mut left = Columns::new(left).expect("slices of one length");
                let left = Held::<T, [T]>::Slices(&mut left);
                let Ok(()) = in_turn(left, via, rows, rest, stack, &after);
            }
        }
        Layout::Opaque => unreachable!("an opaque block has no regions"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use dyn_stack::MemBuffer;
    use rstest::rstest;

    use super::super::tests::{columns as slices, Opaque, PACKINGS};
    use super::super::{ColumnMajor, ONE_PASS, PASS};
    use super::*;
    use crate::observe::lock;
    use crate::parallel::testing::in_pool;

    /// What the kernel takes, a multiple of no cache line.
    fn need(width: usize, _: Threads) -> StackReq {
        StackReq::new::<f64>(3 * width + 1)
    }

    /// Doubles each entry and adds its row and its place in the pack, by way of its stack.
    fn kernel(pack: PackMut<'_, f64>, _: Threads, stack: &mut MemStack) {
        let width = pack.width();
        let (mut staged, _) = stack.make_with(3 * width + 1, |_| f64::NAN);
        for (i, row) in pack.into_flat().chunks_exact_mut(width).enumerate() {
            for (j, (v, cell)) in row.iter_mut().zip(staged.iter_mut()).enumerate() {
                *cell = 2.0 * *v + (i + width * j) as f64;
                *v = *cell;
            }
        }
    }

    fn count(threads: usize) -> Threads {
        Threads::Count(NonZeroUsize::new(threads).unwrap())
    }

    /// `block`, filled column by column, comes to the same as its columns alone do in turn, on
    /// `room` or else what the plan asks for, with a budget of four in a pool of four: each pack
    /// of the plan once, told `each`.
    fn check<M: MatrixMut<f64> + ?Sized + Send>(
        block: &mut M,
        packing: Packing,
        most: usize,
        room: Option<StackReq>,
        each: Option<usize>,
    ) {
        let (rows, columns) = (block.rows(), block.columns());
        let label = format!("{rows} by {columns}, {packing:?}, {most} at once");
        let mut want = slices(rows, columns);
        (want.iter().enumerate()).for_each(|(c, from)| block.write_column(c, from));
        let mut alone = Columns::new(&mut want).unwrap();
        let mut buffer = MemBuffer::new(scratch_for(&mut alone, packing, |w| need(w, count(4))));
        let in_turn = |pack: PackMut<'_, f64>, stack: &mut MemStack| {
            kernel(pack, count(4), stack);
            Ok::<(), ()>(())
        };
        by_packs(&mut alone, packing, MemStack::new(&mut buffer), in_turn).unwrap();

        let ran = Mutex::new(Vec::new());
        in_pool(4, || {
            let at_once = ParallelPacks::new(packing, count(4), need).with_max_packs(most);
            let mut buffer = MemBuffer::new(room.unwrap_or_else(|| at_once.scratch_for(block)));
            at_once.run(block, MemStack::new(&mut buffer), |pack, threads, stack| {
                lock(&ran).push((pack.width(), threads));
                kernel(pack, threads, stack);
            });
        });
        let at_once = most.min(4).min(packing.packs(columns).len()).max(1);
        let each = count(each.unwrap_or(4 / at_once));
        let mut ran = ran.into_inner().unwrap();
        ran.sort_by_key(|&(width, _)| std::cmp::Reverse(width));
        let plan = packing.packs(columns).map(|(width, _)| (width, each));
        assert_eq!(ran, plan.collect::<Vec<_>>(), "{label}");
        let mut got = vec![vec![0.0; rows]; columns];
        (got.iter_mut().enumerate()).for_each(|(c, to)| block.read_column(c, to));
        assert_eq!(got, want, "{label}");
    }

    #[rstest]
    #[case(5, 9)]
    #[case(5, 15)]
    #[case(5, 16)]
    #[case(5, 17)]
    #[case(5, 40)]
    #[case::in_several_passes(ONE_PASS + PASS + 3, 15)]
    fn packs_at_once_give_every_layout_what_they_give_in_turn(
        #[case] rows: usize,
        #[case] columns: usize,
        #[values(1, 2, 3, 7)] most: usize,
    ) {
        let mut data = vec![0.0; rows * columns];
        for packing in PACKINGS
            .into_iter()
            .flat_map(|p| [p, p.up_to(1), p.up_to(3)])
        {
            let mut by_row = PackMut::new(&mut data, columns);
            check(&mut by_row, packing, most, None, None);
            let mut by_column = ColumnMajor::new(&mut data, rows).unwrap();
            check(&mut by_column, packing, most, None, None);
            let mut own = slices(rows, columns);
            let mut own = Columns::new(&mut own).unwrap();
            check(&mut own, packing, most, None, None);
        }
    }

    /// The first packs on a share of the budget each, then the rest on all of it, to the same
    /// result, on what the block asks for.
    #[rstest]
    fn only_the_first_packs_share_the_budget(
        #[values(5, ONE_PASS + 3)] rows: usize,
        #[values(9, 17, 33, 39, 40)] columns: usize,
        #[values(0, 1, 2, 3, 4, 9)] first: usize,
        #[values(false, true)] separate: bool,
    ) {
        for packing in PACKINGS {
            let plan: Vec<_> = packing.packs(columns).collect();
            let shared = if first < 2 { 0 } else { first.min(plan.len()) };
            let packs = ParallelPacks::new(packing, count(4), need).with_first_packs(first);
            let mut want = slices(rows, columns);
            let mut alone = Columns::new(&mut want).unwrap();
            let mut buffer = MemBuffer::new(packs.scratch_bound::<f64>(rows, columns));
            let in_turn = |pack: PackMut<'_, f64>, stack: &mut MemStack| {
                kernel(pack, count(4), stack);
                Ok::<(), ()>(())
            };
            by_packs(&mut alone, packing, MemStack::new(&mut buffer), in_turn).unwrap();
            let mut got = slices(rows, columns);
            let ran = Mutex::new(Vec::new());
            let run = |block: &mut dyn MatrixMut<f64>| {
                let mut buffer = MemBuffer::new(packs.scratch_for(block));
                packs.run(block, MemStack::new(&mut buffer), |pack, threads, stack| {
                    lock(&ran).push((pack.width(), threads));
                    kernel(pack, threads, stack);
                });
            };
            in_pool(4, || match separate {
                true => run(&mut Columns::new(&mut got).unwrap()),
                false => {
                    let mut data = got.concat();
                    run(&mut ColumnMajor::new(&mut data, rows).unwrap());
                    got = data.chunks_exact(rows).map(<[f64]>::to_vec).collect();
                }
            });
            assert_eq!(got, want, "{packing:?}");
            let ran = ran.into_inner().unwrap();
            let told = |p| count(if p < shared { 4 / shared.min(4) } else { 4 });
            let (at_once, after) = ran.split_at(shared);
            assert!(at_once.iter().all(|&(_, threads)| threads == told(0)));
            let rest = (shared..plan.len()).map(|p| (plan[p].0, told(p)));
            assert_eq!(after, rest.collect::<Vec<_>>(), "{packing:?}");
        }
    }

    /// Each pack waits for the other, up to a deadline: both are in the kernel at once.
    #[test]
    fn two_packs_run_at_once() {
        let mut data = [0.0; 5 * 16];
        let mut block = PackMut::new(&mut data, 16);
        let (arrived, both) = (Mutex::new(0), Condvar::new());
        let at_once = ParallelPacks::new(Packing::exact(), count(2), |_, _| StackReq::EMPTY);
        in_pool(2, || {
            let mut buffer = MemBuffer::new(at_once.scratch_for(&mut block));
            at_once.run(&mut block, MemStack::new(&mut buffer), |_, _, _| {
                let mut arrived = lock(&arrived);
                *arrived += 1;
                both.notify_all();
                let met = both.wait_timeout_while(arrived, Duration::from_secs(10), |n| *n < 2);
                assert!(!met.unwrap().1.timed_out(), "each pack met the other");
            });
        });
    }

    /// An opaque block, or no room for two: on the function [`scratch_for`], told all four.
    #[rstest]
    fn packs_that_cannot_run_at_once_run_in_turn_on_the_whole_budget(
        #[values(3, 8, 20)] columns: usize,
    ) {
        let mut data = vec![0.0; 5 * columns];
        let mut block = ColumnMajor::new(&mut data, 5).unwrap();
        let packing = Packing::exact();
        let room = scratch_for::<f64, _>(&mut block, packing, |w| need(w, count(4)));
        check(&mut block, packing, 4, Some(room), Some(4));
        check(&mut Opaque(block), packing, 4, None, Some(4));
    }

    /// Of every block no wider; each pack then has its room.
    #[rstest]
    #[case::most_for_a_wide_pack(need)]
    #[case::most_for_one_column(|width, _| StackReq::new::<f64>(if width == 1 { 100 } else { 0 }))]
    #[case::most_on_many_threads(|width, threads: Threads| {
        StackReq::new_aligned::<u8>(1 + threads.tasks() * width * 50, 128)
    })]
    fn the_bound_covers_every_narrower_block(
        #[case] kernel: fn(usize, Threads) -> StackReq,
        #[values(2, 4, 8)] most: usize,
        #[values(2, 3, usize::MAX)] first: usize,
    ) {
        in_pool(8, || {
            for packing in PACKINGS
                .into_iter()
                .flat_map(|p| [p, p.up_to(1), p.up_to(3)])
            {
                let at_once = ParallelPacks::new(packing, count(8), kernel)
                    .with_max_packs(most)
                    .with_first_packs(first);
                for widest in [1, 8, 9, 17, 32, 40] {
                    let mut buffer = MemBuffer::new(at_once.scratch_bound::<f64>(5, widest));
                    let stack = MemStack::new(&mut buffer);
                    for columns in 1..=widest {
                        let mut data = vec![0.0; 5 * columns];
                        let mut block = ColumnMajor::new(&mut data, 5).unwrap();
                        let holds = stack.can_hold(at_once.scratch_for(&mut block));
                        assert!(holds, "{columns} of {widest}, {packing:?}");
                        at_once.run(&mut block, stack, |pack, threads, stack| {
                            assert!(stack.can_hold(kernel(pack.width(), threads)));
                        });
                    }
                }
            }
        });
    }

    #[test]
    fn the_bound_of_what_no_stack_holds_overflows() {
        let huge = |width, _| StackReq::new::<u8>(if width == 1 { usize::MAX / 4 } else { 1 });
        in_pool(8, || {
            let at_once = ParallelPacks::new(Packing::exact(), count(8), huge);
            assert_eq!(at_once.scratch_bound::<u8>(1, 64), StackReq::OVERFLOW);
        });
    }
}
