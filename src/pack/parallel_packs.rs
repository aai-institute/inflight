//! Several of a block's packs at once, each task in its own region of the stack.

use std::convert::Infallible;
use std::num::NonZeroUsize;

use dyn_stack::{MemStack, StackReq};

use super::{
    bound, by_packs, carve, carved, in_turn, laid_out, route, routed, scratch_bound, scratch_for,
    Buffer, Columns, Held, Layout, MatrixMut, PackMut, Packing, Via,
};
use crate::parallel::{Pieces, Regions, Split, Threads};

/// Several of a block's packs at once, on a budget of threads: [`by_packs`] split over tasks, which
/// take the packs in order, each the next whenever it is done with one.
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
    /// How many of a block's first packs share the budget; the rest follow in turn.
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

    /// Only a block's first `packs` share the budget, all of them unless told otherwise; the rest
    /// run after them, one after another, each on all of it. That is for a kernel that uses threads
    /// itself, where few packs left at the end would leave some idle: of five packs on four
    /// threads, the first four run at once and the fifth on all four.
    ///
    /// [`with_max_packs`](Self::with_max_packs) limits how many of these first packs run at a
    /// time. Fewer than 2 run every pack one after another.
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
    /// fewer than two, if `block`'s columns cannot be split, as those of a type of your own or of a
    /// view that reaches one entry twice, or if `stack` has no room for two. Those past
    /// [`with_first_packs`](Self::with_first_packs) always do, after the others.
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
                return self.at_once(
                    laid_out,
                    via,
                    regions,
                    stack,
                    told(each),
                    told(self.threads),
                );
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

    /// Runs `kernel` on the first packs, two or more, of a block of these rows, columns and layout, a
    /// task to each of `regions` of `stack`; then `after` on the rest in turn.
    fn at_once<T: Copy + Default + Send>(
        &self,
        (rows, columns, layout): (usize, usize, Layout<'_, T>),
        via: Via,
        regions: Regions,
        stack: &mut MemStack,
        kernel: impl Fn(PackMut<'_, T>, &mut MemStack) -> Result<(), Infallible> + Sync,
        after: impl Fn(PackMut<'_, T>, &mut MemStack) -> Result<(), Infallible>,
    ) {
        let plan = self.packing.packs(columns);
        let ends = plan.clone().take(self.first).scan(0, |end, (_, filled)| {
            *end += filled;
            Some(*end)
        });
        let starts: Vec<usize> = std::iter::once(0).chain(ends).collect();
        let nth = |pack| plan.clone().nth(pack).expect("a pack of the plan");
        // No later pack is wider than the first a task takes.
        let cells = |pack| rows.saturating_mul(carved(via, [nth(pack).0; 2]));
        let run = |pack, mut block: Held<'_, T, [T]>, buffer: &mut Buffer<'_, T>, stack: &mut _| {
            let (width, filled) = nth(pack);
            let Ok(()) = buffer.run(&mut block, rows, 0..filled, width, stack, &mut &kernel);
        };
        let (mut slices, mut last_slices);
        let rest: Held<'_, T, [T]> = match layout {
            Layout::Strided(block) => Held::Strided(through_buffers(
                regions,
                stack,
                block,
                &starts,
                cells,
                |pack, block, buffer, stack| run(pack, Held::Strided(block), buffer, stack),
            )),
            Layout::Slices(block) => {
                slices = block.all();
                let rest = through_buffers(
                    regions,
                    stack,
                    &mut slices[..],
                    &starts,
                    cells,
                    |pack, block, buffer, stack| {
                        let mut block = Columns::new(block).expect("slices of one length");
                        run(pack, Held::Slices(&mut block), buffer, stack);
                    },
                );
                last_slices = Columns::new(rest).expect("slices of one length");
                Held::Slices(&mut last_slices)
            }
            Layout::Opaque => unreachable!("an opaque block has no regions"),
        };
        let rest_plan = plan.skip(self.first);
        let Ok(()) = in_turn(rest, via, rows, rest_plan, stack, after);
    }
}

/// `run` on each pack of `block`, cut at `starts`, a task to each of `regions`, which copies the packs
/// it takes to one buffer, of `cells` for the first of them; what is past the last start comes back.
/// A task carves in its own region, so it is the first to touch the memory, and none where no pack is
/// left.
fn through_buffers<T: Copy + Default, P: Split>(
    regions: Regions,
    stack: &mut MemStack,
    block: P,
    starts: &[usize],
    cells: impl Fn(usize) -> usize + Sync,
    run: impl Fn(usize, P, &mut Buffer<'_, T>, &mut MemStack) + Sync,
) -> P {
    let (block, rest) = block.split_at(starts[starts.len() - 1]);
    regions.run_items(stack, Pieces::new(block, starts), |packs, stack| {
        let mut packs = packs.peekable();
        let Some(&(first, _)) = packs.peek() else {
            return;
        };
        let (mut data, stack) = carve(stack, cells(first));
        let mut buffer = Buffer::new(data.as_deref_mut().unwrap_or_default());
        packs.for_each(|(pack, block)| run(pack, block, &mut buffer, stack));
    });
    rest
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
    /// of the plan once, the `first` told `each` and the rest all four.
    fn check<M: MatrixMut<f64> + ?Sized + Send>(
        block: &mut M,
        packing: Packing,
        [most, first]: [usize; 2],
        room: Option<StackReq>,
        each: Option<usize>,
    ) {
        let (rows, columns) = (block.rows(), block.columns());
        let label = format!("{rows} by {columns}, {packing:?}, {most} at once of {first}");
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
            let at_once = ParallelPacks::new(packing, count(4), need)
                .with_max_packs(most)
                .with_first_packs(first);
            let mut buffer = MemBuffer::new(room.unwrap_or_else(|| at_once.scratch_for(block)));
            at_once.run(block, MemStack::new(&mut buffer), |pack, threads, stack| {
                lock(&ran).push((pack.width(), threads));
                kernel(pack, threads, stack);
            });
        });
        let shared = first.min(packing.packs(columns).len());
        let each = each.unwrap_or(4 / most.min(4).min(shared).max(1));
        let told = |p| count(if p < shared { each } else { 4 });
        let mut ran = ran.into_inner().unwrap();
        ran.sort_by_key(|&(width, _)| std::cmp::Reverse(width));
        let plan = (packing.packs(columns).enumerate()).map(|(p, (width, _))| (width, told(p)));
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
        #[values(0, 1, 2, 3, 4, usize::MAX)] first: usize,
    ) {
        let mut data = vec![0.0; rows * columns];
        for packing in PACKINGS
            .into_iter()
            .flat_map(|p| [p, p.up_to(1), p.up_to(3)])
        {
            let mut by_row = PackMut::new(&mut data, columns);
            check(&mut by_row, packing, [most, first], None, None);
            let mut by_column = ColumnMajor::new(&mut data, rows).unwrap();
            check(&mut by_column, packing, [most, first], None, None);
            let mut own = slices(rows, columns);
            let mut own = Columns::new(&mut own).unwrap();
            check(&mut own, packing, [most, first], None, None);
        }
    }

    #[cfg(feature = "nalgebra")]
    #[test]
    fn packs_at_once_of_interleaved_columns_give_what_they_give_in_turn() {
        let mut data = Vec::new();
        let mut block = super::super::tests::interleaved(&mut data);
        for packing in PACKINGS.into_iter().flat_map(|p| [p, p.up_to(1)]) {
            check(&mut block, packing, [4, usize::MAX], None, None);
        }
    }

    /// Of two full packs and one padded, one task takes the first and stays at it until the other has
    /// run both others through one buffer: the spare column holds nothing of the pack before.
    #[test]
    fn a_padded_pack_after_a_full_one_has_an_empty_spare_column() {
        let mut data = [1.0; 5 * 23];
        let mut block = ColumnMajor::new(&mut data, 5).unwrap();
        let (sums, ran) = (Mutex::new(Vec::new()), Condvar::new());
        let at_once = ParallelPacks::new(Packing::padded(), count(2), |_, _| StackReq::EMPTY);
        in_pool(2, || {
            let mut buffer = MemBuffer::new(at_once.scratch_for(&mut block));
            at_once.run(&mut block, MemStack::new(&mut buffer), |pack, _, _| {
                let mut sums = lock(&sums);
                sums.push(pack.into_flat().iter().sum::<f64>());
                ran.notify_all();
                let (first, limit) = (sums.len() == 1, Duration::from_secs(10));
                let met = ran.wait_timeout_while(sums, limit, |sums| first && sums.len() < 3);
                assert!(
                    !met.unwrap().1.timed_out(),
                    "the other task ran both others"
                );
            });
        });
        let mut sums = sums.into_inner().unwrap();
        sums.sort_by(f64::total_cmp);
        assert_eq!(sums, [35.0, 40.0, 40.0]);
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
        check(&mut block, packing, [4, usize::MAX], Some(room), Some(4));
        check(&mut Opaque(block), packing, [4, usize::MAX], None, Some(4));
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
