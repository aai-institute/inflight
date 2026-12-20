//! Two-step items on the calling thread alone start no rayon pool. Its own test binary: any other
//! test would start the global pool first.

use std::thread;

use inflight::parallel::Threads;
use inflight::{Control, Outcome};
mod common;
use common::{Failure, Named, CALL};

#[test]
fn two_step_items_on_one_thread_stay_on_the_calling_thread_and_build_no_pool() {
    let caller = thread::current().id();
    let done = Control::new().run(CALL, |call| {
        call.each("items", 0..4)
            .named(|_, _| Named("item"))
            .prepare_serially(|item, _| {
                assert_eq!(thread::current().id(), caller, "prepared on another thread");
                Ok::<i32, Failure>(item)
            })
            .in_parallel(Threads::ONE)
            .try_map(|item, _| {
                assert_eq!(thread::current().id(), caller, "finished on another thread");
                Ok(item)
            })
    });
    assert_eq!(done, Ok(Outcome::Completed(vec![0, 1, 2, 3])));
    let built = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build_global();
    assert!(built.is_ok(), "one thread started rayon's global pool");
}
