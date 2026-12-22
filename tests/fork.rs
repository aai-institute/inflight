//! Runs without the test harness, whose threads a fork would not copy.

#[cfg(unix)]
#[path = "common/forked.rs"]
mod forked;

fn main() {
    #[cfg(unix)]
    pools::main();
}

#[cfg(unix)]
mod pools {
    use std::num::NonZeroUsize;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use dyn_stack::{MemBuffer, MemStack, StackReq};
    use inflight::parallel::{isolated, par_split, Blocks, Regions, Threads};
    use pyo3::prelude::*;
    use rayon::prelude::*;

    use crate::forked::in_a_child;

    const COUNT: Threads = Threads::Count(NonZeroUsize::new(2).unwrap());

    /// Every first use after which rayon's global pool is started.
    const FIRST_USES: [(&str, fn()); 4] = [
        ("tasks", || assert_eq!(Threads::All.tasks(), 2)),
        ("par_split", || assert_eq!(split(), 100_000)),
        ("Regions::run", || assert_eq!(regions(), 2)),
        ("isolated", || isolated(|| ()).unwrap()),
    ];

    pub fn main() {
        Python::initialize();
        Python::attach(|py| {
            // Starts no pool, so every child below starts its own.
            let want = work(Threads::ONE);
            for (first, use_pool) in FIRST_USES {
                in_a_child(py, "before any use", || {
                    let two = rayon::ThreadPoolBuilder::new().num_threads(2);
                    two.build_global().unwrap();
                    use_pool();
                    in_a_child(py, first, || without_the_pool(&want));
                    assert_eq!(Threads::All.tasks(), 2, "the parent goes on");
                    assert_eq!(work(Threads::All), want, "the parent goes on");
                });
            }
        });
        println!("fork: ok");
    }

    fn without_the_pool(want: &Work) {
        for threads in [COUNT, Threads::All] {
            assert_eq!(threads.tasks(), 1);
            assert_eq!(work(threads), *want, "{threads:?}");
        }
        assert_eq!((split(), regions()), (100_000, 2));
        // Pools the child builds have their threads.
        let inside = || (Threads::All.tasks(), work(Threads::All));
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build();
        assert_eq!(pool.unwrap().install(inside), (2, want.clone()));
        assert_eq!(isolated(inside).unwrap(), (2, want.clone()));
    }

    type Work = (f64, Vec<usize>, Vec<u64>, Vec<usize>, u32);

    /// One result of each kind of split under a budget.
    fn work(threads: Threads) -> Work {
        let x: Vec<f64> = (0..100_000).map(|i| 1.0 / f64::from(i + 1)).collect();
        let sum = threads.fold_tree(
            Blocks::new(&x[..], 1000),
            |(_, x)| x.iter().sum::<f64>(),
            |l, r| l + r,
        );
        let mapped = threads.schedule(1).map(0..1000usize, |k, x, _| k + x);
        let mut chunked = vec![0u64; 10_000];
        threads.for_each_chunk(&mut chunked[..], 10, |start, chunk| {
            (start as u64..).zip(chunk).for_each(|(i, x)| *x = i);
        });
        let mut items = vec![0usize; 1000];
        threads.for_each_item(&mut items[..], |i, x| *x = i);
        let keys: Vec<u32> = (0..100_000).map(|k| (k * 7_919) % 1_009).collect();
        let (_, order) = threads.group_by_key::<u32>(&keys, 1_009);
        let placed = order.gather(threads, &keys);
        (sum, mapped, chunked, items, placed[50_000])
    }

    /// The items `par_split` hands out.
    fn split() -> usize {
        par_split(0..100_000usize).map(|(_, part)| part.len()).sum()
    }

    /// The regions that ran, of two.
    fn regions() -> usize {
        let region = StackReq::new::<u64>(8);
        let mut buffer = MemBuffer::new(region.array(2));
        let stack = MemStack::new(&mut buffer);
        let ran = AtomicUsize::new(0);
        Regions::fitting(stack, region, 2).run(stack, |_| {
            ran.fetch_add(1, Relaxed);
        });
        ran.into_inner()
    }
}
