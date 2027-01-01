//! How many threads a computation may use, and how a loop splits under that budget.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use super::{pool, split::workers, Split};
use crate::observe::lock;

/// The threads a computation may use; no result's bits depend on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Threads {
    /// Every thread of the caller's rayon pool.
    All,
    /// At most `n` threads at a time, whatever the pool's size; `Count(1)` runs on the calling
    /// thread.
    Count(NonZeroUsize),
}

impl Threads {
    /// The calling thread alone.
    pub const ONE: Self = Self::Count(NonZeroUsize::MIN);

    /// The most threads it runs at a time: no more than the current pool has, and one in a
    /// [forked child](super) without the pool's threads. The calling thread alone asks no pool, as
    /// outside one rayon would build its global pool.
    #[must_use]
    pub fn tasks(self) -> usize {
        match self {
            Self::ONE => 1,
            Self::All => pool::threads(),
            Self::Count(n) => n.get().min(pool::threads()),
        }
    }

    /// Items per task, at least `grain`, in at most [`tasks`](Self::tasks) tasks under a count;
    /// `None` when one task takes all `len` or one thread runs, which leaves them on the calling
    /// thread. [`Schedule::map`] takes only whether to split from it under a count: rayon halves
    /// its items, into as many tasks as fit.
    #[must_use]
    pub fn per_task(self, len: usize, grain: usize) -> Option<usize> {
        let tasks = self.tasks();
        let per = match self {
            Self::All => grain.max(1),
            Self::Count(_) => bounded_per(len, grain, tasks),
        };
        (per < len && tasks > 1).then_some(per)
    }

    /// The budget of work nested in each of `tasks` tasks of a split loop: an equal share of a
    /// count, at least one.
    pub(crate) fn within_task(self, tasks: usize) -> Self {
        match self {
            Self::All => Self::All,
            Self::Count(n) => {
                NonZeroUsize::new(n.get() / tasks.max(1)).map_or(Self::ONE, Self::Count)
            }
        }
    }

    /// The budgets of a split's two tasks: a count's halves, the larger second, so an odd count
    /// keeps every thread. A budget of one halves into two of one: fork only when
    /// [`tasks`](Self::tasks) is above one.
    pub(crate) fn halves(self) -> (Self, Self) {
        let larger = match self {
            Self::All => Self::All,
            Self::Count(n) => NonZeroUsize::new(n.get().div_ceil(2)).map_or(Self::ONE, Self::Count),
        };
        (self.within_task(2), larger)
    }

    /// How a loop over items splits under this budget, at least `grain` items a task.
    #[must_use]
    pub const fn schedule(self, grain: usize) -> Schedule {
        Schedule {
            threads: self,
            grain,
        }
    }
}

/// Items per piece when `len` items split into at most `tasks` pieces of at least `grain`, and at
/// least one.
pub(crate) fn bounded_per(len: usize, grain: usize, tasks: usize) -> usize {
    grain.max(len.div_ceil(tasks)).max(1)
}

/// How a loop over items splits under a budget: into tasks of at least a grain of items, each item
/// under the budget its task leaves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    threads: Threads,
    grain: usize,
}

impl Schedule {
    /// `f` of each item and its position, in item order, each under the budget its task leaves it.
    ///
    /// Items that are a load and a store, over slices, run faster in
    /// [`for_each_chunk`](Threads::for_each_chunk), whose loop over a chunk is the caller's own: a
    /// gather of 160M `f64` through a grouped panel's row order, at 4 threads, takes 0.14 s in
    /// chunks ([`Permutation::gather`](super::Permutation::gather)) against 0.16 s here.
    pub fn map<X: Send, R: Send>(
        &self,
        items: impl IntoIterator<Item = X>,
        f: impl Fn(usize, X, Threads) -> R + Sync,
    ) -> Vec<R> {
        self.map_init(|| (), items, move |(), k, x, threads| f(k, x, threads))
    }

    /// As [`map`](Self::map), each task reusing one `init()` across its items.
    ///
    /// A task done with its run of items takes over half of another's, so heavy ones side by side run
    /// at once.
    pub fn map_init<S, X: Send, R: Send>(
        &self,
        init: impl Fn() -> S + Sync,
        items: impl IntoIterator<Item = X>,
        f: impl Fn(&mut S, usize, X, Threads) -> R + Sync,
    ) -> Vec<R> {
        let (items, grain) = (Vec::from_iter(items), self.grain.max(1));
        let count = items.len();
        let tasks = self.threads.tasks().min(count.div_ceil(grain));
        if tasks <= 1 {
            let mut s = init();
            return (items.into_iter().enumerate())
                .map(|(k, x)| f(&mut s, k, x, self.threads))
                .collect();
        }
        let within_task = self.threads.within_task(tasks);
        // Items and results stay where they are, each run a part of both: moved into slots and out
        // again on one thread, 50,000 items of a microsecond took 1.3 times as long on four.
        let mut items: Vec<_> = items.into_iter().map(Some).collect();
        let mut out: Vec<Option<R>> = std::iter::repeat_with(|| None).take(count).collect();
        let runs = Runs::new((0..count, &mut items[..], &mut out[..]), tasks);
        let started = AtomicUsize::new(0);
        workers(tasks, &|| {
            let (mut s, task) = (init(), started.fetch_add(1, Ordering::Relaxed));
            while let Some((ks, items, results)) = runs.claim(task, grain) {
                for ((k, item), result) in ks.zip(items).zip(results) {
                    *result = item.take().map(|x| f(&mut s, k, x, within_task));
                }
            }
        });
        let mut out: Vec<R> = out.into_iter().flatten().collect();
        out.shrink_to_fit();
        out
    }
}

/// What is left to each task: a run of neighbours, whose data tend to share cache lines.
struct Runs<P>(Vec<Mutex<P>>);

impl<P: Split + Default> Runs<P> {
    /// `input` in `tasks` runs of about equal length.
    fn new(input: P, tasks: usize) -> Self {
        let mut rest = input;
        let run = |left| {
            let mid = rest.n_items() / left;
            Mutex::new(take_front(&mut rest, mid))
        };
        Self((1..=tasks).rev().map(run).collect())
    }

    /// The next `grain` items of `task`'s run, or once that is done, of the back half of the longest
    /// run left, all of one no longer than `grain`; `None` where every run is done.
    fn claim(&self, task: usize, grain: usize) -> Option<P> {
        loop {
            {
                let mut own = lock(&self.0[task]);
                let n = own.n_items();
                if n > 0 {
                    return Some(take_front(&mut *own, grain.min(n)));
                }
            }
            let (longest, _) = (self.0.iter())
                .map(|run| (run, lock(run).n_items()))
                .filter(|&(_, n)| n > 0)
                .max_by_key(|&(_, n)| n)?;
            let taken = {
                let mut run = lock(longest);
                let n = run.n_items();
                let kept = take_front(&mut *run, if n <= grain { 0 } else { n / 2 });
                std::mem::replace(&mut *run, kept)
            };
            // Empty where another task was faster: then look again.
            *lock(&self.0[task]) = taken;
        }
    }
}

/// The first `mid` items of `input`, which keeps the rest.
fn take_front<P: Split + Default>(input: &mut P, mid: usize) -> P {
    let (front, rest) = std::mem::take(input).split_at(mid);
    *input = rest;
    front
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parallel::testing::in_pool;

    fn count(n: usize) -> Threads {
        Threads::Count(NonZeroUsize::new(n).unwrap())
    }

    /// Every task calls the one `init` by reference, so it may own what cannot leave its thread.
    #[test]
    fn an_init_need_not_be_send() {
        let one = std::sync::Mutex::new(1);
        let guard = one.lock().unwrap();
        let out = count(2)
            .schedule(1)
            .map_init(move || *guard, 0..4, |s, _, x, _| *s + x);
        assert_eq!(out, [1, 2, 3, 4]);
    }

    #[test]
    fn all_splits_by_the_grain() {
        in_pool(4, || {
            for len in [0, 1, 2, 7, 100, 4097] {
                for grain in [0, 1, 625] {
                    let per = grain.max(1);
                    let split = Threads::All.per_task(len, grain);
                    assert_eq!(split, (per < len).then_some(per));
                }
            }
        });
    }

    #[test]
    fn a_count_splits_into_at_most_its_tasks() {
        in_pool(9, || {
            for n in 1..=9 {
                for len in [0, 1, 2, 7, 8, 9, 100, 4097, 100_003] {
                    for grain in [0, 1, 625] {
                        let Some(per) = count(n).per_task(len, grain) else {
                            assert!(
                                n == 1 || len <= grain.max(1),
                                "{len} rows unsplit under {n}"
                            );
                            continue;
                        };
                        let tasks = len.div_ceil(per);
                        assert!(
                            per >= grain && (2..=n).contains(&tasks),
                            "{len} in {tasks} under {n}"
                        );
                        if grain <= 1 && len >= n * n {
                            assert_eq!(tasks, n, "{len} rows under {n}");
                        }
                    }
                }
            }
        });
    }

    #[test]
    fn a_count_splits_into_at_most_the_pools_threads() {
        in_pool(3, || {
            assert_eq!(count(8).per_task(100, 1), Some(34));
        });
        in_pool(1, || {
            for threads in [Threads::All, count(8)] {
                assert_eq!(threads.per_task(100, 1), None, "{threads:?}");
            }
        });
    }

    #[test]
    fn nested_work_shares_a_count() {
        assert_eq!(Threads::All.within_task(5), Threads::All);
        assert_eq!(count(7).within_task(2), count(3));
        assert_eq!(count(3).within_task(3), Threads::ONE);
        assert_eq!(count(2).within_task(3), Threads::ONE);
        assert_eq!(count(7).halves(), (count(3), count(4)));
        assert_eq!(count(1).halves(), (Threads::ONE, Threads::ONE));
        assert_eq!(count(4).within_task(0), count(4));
    }

    #[test]
    fn a_schedule_shares_the_budget_among_its_tasks() {
        let budgets = in_pool(8, || count(4).schedule(1).map(0..2, |k, _, t| (k, t)));
        assert_eq!(budgets, [(0, count(2)), (1, count(2))]);
        let serial = in_pool(8, || count(4).schedule(5).map(0..2, |_, _, t| t));
        assert_eq!(serial, [count(4), count(4)]);
    }

    /// A count runs its tasks at once, never more, each under its share, whether or not it is a power
    /// of two or divides the length.
    #[test]
    fn a_count_runs_its_tasks_at_once() {
        use crate::parallel::count::{counted, peak};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        let cases = [(4, 2441, 4), (4, 2442, 4), (4, 2443, 4), (4, 2444, 4)];
        let short = [(3, 2441, 3), (4, 3, 3), (4, 7, 4), (3, 7, 3)];
        for (n, len, want) in cases.into_iter().chain(short) {
            let arrived = AtomicUsize::new(0);
            let mut budgets = Vec::new();
            let most = peak(4, || {
                budgets = count(n).schedule(1).map_init(
                    || true,
                    0..len,
                    |first, _, _, nested| {
                        // Each task's first item waits for the others, then holds a while so
                        // any task beyond them overlaps.
                        if std::mem::replace(first, false) {
                            counted(|| {
                                arrived.fetch_add(1, Ordering::SeqCst);
                                let deadline = Instant::now() + Duration::from_secs(10);
                                while arrived.load(Ordering::SeqCst) < want
                                    && Instant::now() < deadline
                                {
                                    std::hint::spin_loop();
                                }
                                std::thread::sleep(Duration::from_millis(20));
                            });
                        }
                        nested
                    },
                );
            });
            assert_eq!(most, want, "len {len} under {n}");
            let share = count(n).within_task(want);
            assert!(budgets.iter().all(|&b| b == share), "len {len} under {n}");
        }
    }

    /// Four heavy items ahead of many light ones run at once: each waits to see all four started,
    /// which it cannot where one task holds two of them.
    #[test]
    fn heavy_neighbours_run_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        for threads in [Threads::All, count(4)] {
            let started = AtomicUsize::new(0);
            let together = in_pool(4, || {
                threads.schedule(1).map(0..1000, |k, x, _| {
                    assert_eq!(k, x);
                    if k >= 4 {
                        return true;
                    }
                    started.fetch_add(1, Ordering::SeqCst);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while started.load(Ordering::SeqCst) < 4 && Instant::now() < deadline {
                        std::hint::spin_loop();
                    }
                    Instant::now() < deadline
                })
            });
            assert_eq!(together, [true; 1000], "{threads:?}");
        }
    }

    /// Whoever claims them, every item comes once, at any grain.
    #[test]
    fn runs_hand_out_every_item_once() {
        for (n, tasks) in [(0, 2), (1, 4), (7, 3), (1000, 4), (1001, 7)] {
            for grain in [1, 3, 400, usize::MAX] {
                let runs = Runs::new(0..n, tasks);
                let mut seen = vec![0; n];
                // The first task claims twice as often as the others together.
                let mut turn = (0..tasks).flat_map(|t| [0, 0, t]).cycle();
                while let Some(claimed) = runs.claim(turn.next().unwrap(), grain) {
                    seen[claimed].iter_mut().for_each(|x| *x += 1);
                }
                assert_eq!(seen, vec![1; n], "{n} on {tasks} by {grain}");
            }
        }
    }

    #[test]
    fn chunks_cover_the_slice_once_with_their_starts() {
        let mut x = vec![usize::MAX; 1000];
        in_pool(4, || {
            Threads::All.for_each_chunk(&mut x[..], 7, |start, chunk| {
                (start..).zip(chunk).for_each(|(i, x)| *x = i);
            });
        });
        assert_eq!(x, (0..1000).collect::<Vec<_>>());
    }

    #[test]
    fn a_count_runs_at_most_its_threads_in_chunks() {
        use crate::parallel::count::{counted, peak};
        for (budget, seen) in [(Threads::ONE, 1..=1), (count(3), 2..=3)] {
            let peak = peak(8, || {
                let mut x = vec![0u64; 1 << 16];
                budget.for_each_chunk(&mut x[..], 1, |_, chunk| {
                    counted(|| std::thread::sleep(std::time::Duration::from_millis(20)));
                    chunk.fill(1);
                });
            });
            assert!(seen.contains(&peak), "{peak} threads under {budget:?}");
        }
    }
}
