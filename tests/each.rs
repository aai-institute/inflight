//! A scope's repeated work: items counted, each after a safe point, serial, in parallel, and in
//! two steps.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::Duration;

use inflight::parallel::testing::in_pool;
use inflight::parallel::Threads;
use inflight::{run, Control, ControlRef, Ended, Flag, Interruption, Outcome};
mod common;
use common::{AsOne, Failure, Named, Recorder, CALL};

fn interrupted<R>() -> Outcome<R> {
    Outcome::Interrupted {
        reason: Interruption::Requested,
        residue: (),
    }
}

#[test]
fn serial_items_run_in_order_each_in_its_part_and_counted() {
    let (recorder, outbox) = Recorder::<Named>::new();
    let heard = AsOne::default();
    let control = Control::new().observed_by(&recorder).observed_by(&heard);
    let squares = run(&control, CALL, |call| {
        call.each("items", [1u64, 2, 3])
            .named(|_, _| Named("item"))
            .try_map(|item, part| part.check().map(|()| item * item))
    });
    assert_eq!(squares, Outcome::Completed(vec![1, 4, 9]));
    assert_eq!(
        heard.progress(),
        [(0, Some(3)), (1, Some(3)), (2, Some(3)), (3, Some(3))]
    );
    let record = outbox.record();
    assert_eq!(record.children.len(), 3);
    assert!((record.children.iter())
        .all(|(name, part)| { *name == Named("item") && part.ended() == Some(Ended::Completed) }));
}

#[test]
fn an_unnamed_item_runs_in_the_scope_that_counts_it() {
    let (recorder, outbox) = Recorder::<Named>::new();
    let done = run(ControlRef::listening(&recorder), CALL, |call| {
        call.each("items", 0..4u64)
            .try_for_each(|_, scope| scope.check())
    });
    assert_eq!(done, Outcome::Completed(()));
    let record = outbox.record();
    assert!(record.children.is_empty());
    assert_eq!(
        record.progress.map(|p| (p.done, p.total)),
        Some((4, Some(4)))
    );
}

#[test]
fn serial_items_stop_at_the_first_that_fails() {
    let ran = AtomicUsize::new(0);
    let failed = Control::new().run(CALL, |call| {
        call.each("items", 0..10).try_for_each(|item, _| {
            ran.fetch_add(1, Ordering::Relaxed);
            if item == 2 {
                return Err(Failure::Bad);
            }
            Ok(())
        })
    });
    assert_eq!(failed, Err(Failure::Bad));
    assert_eq!(ran.into_inner(), 3);
}

#[test]
fn an_interruption_stops_before_the_next_item() {
    let stop = Flag::new();
    let ran = AtomicUsize::new(0);
    let outcome = run(&Control::new().interruptible_by(&stop), CALL, |call| {
        call.each("items", 0..10).try_for_each(|item, _| {
            ran.fetch_add(1, Ordering::Relaxed);
            if item == 2 {
                stop.raise(Interruption::Requested);
            }
            Ok::<(), Interruption>(())
        })
    });
    assert_eq!(outcome, interrupted());
    assert_eq!(ran.into_inner(), 3);
}

#[test]
fn parallel_items_keep_item_order_at_every_thread_count() {
    for threads in 1..=4 {
        let heard = AsOne::default();
        let squares = in_pool(threads, || {
            run(ControlRef::listening(&heard), CALL, |call| {
                call.each("items", 0..100u64)
                    .named(|_, _| Named("item"))
                    .in_parallel(Threads::All)
                    .try_map(|item, part| part.check().map(|()| item * item))
            })
        });
        let expected: Vec<u64> = (0..100).map(|item| item * item).collect();
        assert_eq!(squares, Outcome::Completed(expected));
        assert_eq!(heard.progress().last(), Some(&(100, Some(100))));
    }
}

// The prototype's map ran every item after a failure: 1000 of 1000.
#[test]
fn parallel_items_stop_starting_once_one_fails() {
    for threads in [1, 4] {
        let ran = AtomicUsize::new(0);
        let failed = in_pool(threads, || {
            Control::new().run(CALL, |call| {
                call.each("items", 0..1000)
                    .in_parallel(Threads::All)
                    .try_for_each(|item, _| {
                        ran.fetch_add(1, Ordering::Relaxed);
                        // Long enough for every other thread to see the failure.
                        std::thread::sleep(Duration::from_millis(1));
                        match item {
                            0 => Err(Failure::Bad),
                            _ => Ok(()),
                        }
                    })
            })
        });
        assert_eq!(failed, Err(Failure::Bad));
        let ran = ran.into_inner();
        assert!(ran <= 2 * threads, "{ran} items ran on {threads} threads");
    }
}

#[test]
fn two_step_items_prepare_serially_largest_first_and_return_in_item_order() {
    for threads in 1..=4 {
        let prepared = Mutex::new(Vec::new());
        let (recorder, outbox) = Recorder::<Named>::new();
        let doubled = in_pool(threads, || {
            run(ControlRef::listening(&recorder), CALL, |call| {
                call.each("items", [3u64, 9, 1, 7])
                    .named(|_, _| Named("item"))
                    .largest_first(|&item| item)
                    .prepare_serially(|item, _| {
                        prepared.lock().unwrap().push(item);
                        Ok::<u64, Interruption>(item)
                    })
                    .in_parallel(Threads::All)
                    .try_map(|item, part| part.check().map(|()| 2 * item))
            })
        });
        assert_eq!(doubled, Outcome::Completed(vec![6, 18, 2, 14]));
        assert_eq!(prepared.into_inner().unwrap(), [9, 7, 3, 1]);
        let record = outbox.record();
        assert_eq!(record.children.len(), 4);
        assert_eq!(
            record.progress.map(|p| (p.done, p.total)),
            Some((4, Some(4)))
        );
    }
}

// The prototype prepared all 16 after the first failed.
#[test]
fn preparing_stops_at_the_first_that_fails_and_the_prepared_still_finish() {
    let (prepared, finished) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let failed = in_pool(4, || {
        Control::new().run(CALL, |call| {
            call.each("items", 0..16)
                .named(|_, _| Named("item"))
                .prepare_serially(|item, _| {
                    prepared.fetch_add(1, Ordering::Relaxed);
                    match item {
                        2 => Err(Failure::Bad),
                        _ => Ok(item),
                    }
                })
                .in_parallel(Threads::All)
                .try_map(|item, _| {
                    finished.fetch_add(1, Ordering::Relaxed);
                    Ok(item)
                })
        })
    });
    assert_eq!(failed, Err(Failure::Bad));
    assert_eq!((prepared.into_inner(), finished.into_inner()), (3, 2));
}

#[test]
fn the_first_failed_finish_in_item_order_is_the_error() {
    let failed = in_pool(4, || {
        Control::new().run(CALL, |call| {
            call.each("items", 0..16u64)
                .named(|_, _| Named("item"))
                .largest_first(|&item| item)
                .prepare_serially(|item, _| Ok(item))
                .in_parallel(Threads::All)
                .try_map(|item, _| match item {
                    5 | 11 => Err(Failure::Interrupted(Interruption::Rule(if item == 5 {
                        "five"
                    } else {
                        "eleven"
                    }))),
                    _ => Ok(item),
                })
        })
    });
    assert_eq!(
        failed,
        Ok(Outcome::Interrupted {
            reason: Interruption::Rule("five"),
            residue: (),
        })
    );
}

// The prototype ran in waves of the thread count: the first item's finish would wait for the last
// item's prepare forever, as that prepare waited for the first wave to finish.
#[test]
fn an_item_finishes_while_later_items_are_prepared() {
    let (last_prepared, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let done = in_pool(2, || {
        Control::new().run(CALL, |call| {
            call.each("items", 0..8)
                .named(|_, _| Named("item"))
                .prepare_serially(|item, _| {
                    if item == 7 {
                        last_prepared.send(()).unwrap();
                    }
                    Ok::<i32, Failure>(item)
                })
                .in_parallel(Threads::All)
                .try_map(|item, _| {
                    if item == 0 {
                        let wait = wait.lock().unwrap();
                        wait.recv_timeout(Duration::from_secs(30))
                            .map_err(|_| Failure::Bad)?;
                    }
                    Ok(item)
                })
        })
    });
    assert_eq!(
        done.map(|outcome| outcome.completed().map(|items| items.len())),
        Ok(Some(8))
    );
}

#[test]
fn a_thread_count_bounds_how_many_items_finish_at_once() {
    for (count, bound) in [(1, 1), (2, 2)] {
        let (running, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let threads = Threads::Count(count.try_into().unwrap());
        let done = in_pool(4, || {
            Control::new().run(CALL, |call| {
                call.each("items", 0..12)
                    .named(|_, _| Named("item"))
                    .prepare_serially(|item, _| Ok::<i32, Failure>(item))
                    .in_parallel(threads)
                    .try_map(|item, _| {
                        most.fetch_max(
                            running.fetch_add(1, Ordering::SeqCst) + 1,
                            Ordering::SeqCst,
                        );
                        std::thread::sleep(Duration::from_millis(2));
                        running.fetch_sub(1, Ordering::SeqCst);
                        Ok(item)
                    })
            })
        });
        assert!(done.is_ok());
        let most = most.into_inner();
        assert!(
            most <= bound,
            "{most} finished at once under a count of {count}"
        );
    }
}

#[test]
fn an_interruption_stops_preparing() {
    let stop = Flag::new();
    let prepared = AtomicUsize::new(0);
    let outcome = in_pool(2, || {
        run(&Control::new().interruptible_by(&stop), CALL, |call| {
            call.each("items", 0..16)
                .named(|_, _| Named("item"))
                .prepare_serially(|item, _| {
                    prepared.fetch_add(1, Ordering::Relaxed);
                    if item == 3 {
                        stop.raise(Interruption::Requested);
                    }
                    Ok::<i32, Interruption>(item)
                })
                .in_parallel(Threads::All)
                .try_map(|item, part| part.check().map(|()| item))
        })
    });
    assert_eq!(outcome, interrupted());
    assert_eq!(prepared.into_inner(), 4);
}

#[test]
fn items_of_a_count_leave_the_counting_to_the_caller() {
    let heard = AsOne::default();
    let done = run(&Control::new().observed_by(&heard), CALL, |call| {
        let bytes = call.count(10, "bytes");
        bytes
            .each([3usize, 7])
            .named(|_, _| Named("item"))
            .try_for_each(|size, part| {
                part.check()?;
                bytes.advance(size);
                Ok(())
            })
    });
    assert_eq!(done, Outcome::Completed(()));
    assert_eq!(
        heard.progress(),
        [(0, Some(10)), (3, Some(10)), (10, Some(10))]
    );
}

#[test]
fn two_step_items_of_a_count_advance_it_in_both_steps() {
    let heard = AsOne::default();
    let sizes = in_pool(4, || {
        Control::new().observed_by(&heard).run(CALL, |call| {
            let bytes = call.count(20, "bytes");
            bytes
                .each([3usize, 7])
                .named(|_, _| Named("item"))
                .prepare_serially(|size, _| {
                    bytes.advance(size);
                    Ok::<usize, Failure>(size)
                })
                .in_parallel(Threads::All)
                .try_map(|size, _| {
                    bytes.advance(size);
                    Ok(size)
                })
        })
    });
    assert_eq!(sizes, Ok(Outcome::Completed(vec![3, 7])));
    let progress = heard.progress();
    assert_eq!(progress.first(), Some(&(0, Some(20))));
    assert_eq!(progress.last(), Some(&(20, Some(20))));
    assert_eq!(progress.len(), 5);
}
