//! Runs without the test harness, whose threads a fork would not copy. Python forks: `fork` is unsafe in Rust.

fn main() {
    #[cfg(unix)]
    forked::main();
}

#[cfg(unix)]
mod forked {
    use std::num::NonZeroUsize;

    use inflight::parallel::{isolated, Blocks, Schedule, Threads};
    use pyo3::prelude::*;

    const COUNT: Threads = Threads::Count(NonZeroUsize::new(2).unwrap());

    pub fn main() {
        Python::initialize();
        Python::attach(|py| {
            // The parent has not used the pool: a child builds its own.
            in_a_child(py, "before", || assert_ne!(Threads::All.tasks(), 1));

            assert!(rayon::current_num_threads() > 1, "needs two cores");
            // Asking its size is enough to start it.
            assert_ne!(Threads::All.tasks(), 1);
            let want = [Threads::ONE, COUNT, Threads::All].map(work);
            assert!(want.iter().all(|w| *w == want[0]));

            in_a_child(py, "after", || {
                assert_eq!([COUNT, Threads::All].map(Threads::tasks), [1, 1]);
                for threads in [COUNT, Threads::All] {
                    assert_eq!(work(threads), want[0], "{threads:?}");
                }
                // A pool the child builds has its threads.
                let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build();
                let inside = || (Threads::All.tasks(), work(Threads::All));
                assert_eq!(pool.unwrap().install(inside), (2, want[0].clone()));
                assert_eq!(isolated(|| work(Threads::All)).unwrap(), want[0]);
            });
            assert_eq!(work(Threads::All), want[0], "the parent goes on");
            assert_ne!(Threads::All.tasks(), 1);
        });
        println!("fork: ok");
    }

    /// One result of each kind of split.
    fn work(threads: Threads) -> (f64, Vec<usize>, Vec<u64>, Vec<usize>, u32) {
        let x: Vec<f64> = (0..100_000).map(|i| 1.0 / f64::from(i + 1)).collect();
        let sum = threads.fold_tree(
            Blocks::new(&x[..], 1000),
            |(_, x)| x.iter().sum::<f64>(),
            |l, r| l + r,
        );
        let schedule: Schedule = threads.schedule(1);
        let mapped = schedule.map(0..1000usize, |k, x, _| k + x);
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

    /// Runs `f` in a forked child, which a hang ends by SIGALRM.
    fn in_a_child(py: Python<'_>, when: &str, f: impl FnOnce()) {
        let os = py.import("os").expect("imports os");
        let child: i32 = (os.call_method0("fork"))
            .and_then(|pid| pid.extract())
            .expect("forks");
        if child == 0 {
            let alarm = py
                .import("signal")
                .and_then(|signal| signal.call_method1("alarm", (10,)));
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            // Ends the child here, without the parent's exit handlers.
            let _ = os.call_method1("_exit", (i32::from(alarm.is_err() || ran.is_err()),));
        }
        let (_, status): (i32, i32) = os
            .call_method1("waitpid", (child, 0))
            .and_then(|ended| ended.extract())
            .expect("waits for the child");
        assert_eq!(status, 0, "the wait status of the child forked {when}");
    }
}
