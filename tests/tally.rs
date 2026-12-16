//! Tally: one count over a call, pushed to a closure or polled.

use std::sync::Mutex;

use inflight::{run, Control, Interruption, Tally};
mod common;
use common::{Named, CALL};

const COUNTED: Named = Named("counted");

fn counted(scope: &Named) -> bool {
    *scope == COUNTED
}

#[test]
fn a_closure_hears_the_summed_stages_against_the_stated_total() {
    let heard = Mutex::new(Vec::new());
    let tally = Tally::summing(counted)
        .with_total(14)
        .on_progress(|done, total| heard.lock().unwrap().push((done, total)));
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |first| {
            first.progress(3, Some(7));
            first.progress(3, Some(7));
            Ok::<(), Interruption>(())
        })?;
        call.within(Named("other"), |_| Ok::<(), Interruption>(()))?;
        call.within(COUNTED, |second| {
            second.progress(2, Some(7));
            Ok::<(), Interruption>(())
        })
    });
    assert_eq!(
        heard.into_inner().unwrap(),
        [(3, Some(14)), (7, Some(14)), (9, Some(14)), (14, Some(14))]
    );
}

#[test]
fn counts_from_many_threads_arrive_in_order_and_end_at_the_total() {
    let heard = Mutex::new(Vec::new());
    let tally = Tally::summing(counted)
        .with_total(4000)
        .on_progress(|done, _| heard.lock().unwrap().push(done));
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |stage| {
            std::thread::scope(|threads| {
                for _ in 0..4 {
                    threads.spawn(|| (0..1000).for_each(|_| stage.advance(1, Some(4000))));
                }
            });
            Ok::<(), Interruption>(())
        })
    });
    let heard = heard.into_inner().unwrap();
    assert!(heard.windows(2).all(|w| w[0] < w[1]), "done went backwards");
    assert_eq!(heard.last(), Some(&4000));
}

#[test]
fn a_poll_hands_over_only_a_count_that_moved() {
    let tally = Tally::summing(counted).with_total(10);
    let polls = Mutex::new(Vec::new());
    let _ = run(Control::listening(&tally), CALL, |call| {
        polls.lock().unwrap().push(tally.poll());
        call.within(COUNTED, |stage| {
            stage.progress(4, Some(10));
            polls.lock().unwrap().push(tally.poll());
            polls.lock().unwrap().push(tally.poll());
            Ok::<(), Interruption>(())
        })
    });
    polls.lock().unwrap().push(tally.poll());
    assert_eq!(
        polls.into_inner().unwrap(),
        [None, Some((4, Some(10))), None, Some((10, Some(10)))]
    );
}

#[test]
fn a_tally_without_a_predicate_hears_the_calls_own_progress() {
    let heard = Mutex::new(Vec::new());
    let tally = Tally::new().on_progress(|done, total| heard.lock().unwrap().push((done, total)));
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.progress(1, Some(3));
        call.within(COUNTED, |inner| {
            inner.progress(5, Some(5));
            Ok::<(), Interruption>(())
        })?;
        call.progress(3, Some(3));
        Ok::<(), Interruption>(())
    });
    assert_eq!(heard.into_inner().unwrap(), [(1, Some(3)), (3, Some(3))]);
}

#[test]
fn an_unknown_total_contributes_done_until_the_scope_reports_a_total() {
    let tally = Tally::summing(counted);
    let _ = run(Control::listening(&tally), CALL, |call| {
        call.within(COUNTED, |stage| {
            stage.progress(3, None);
            assert_eq!(tally.poll(), Some((3, Some(3))));
            stage.progress(3, Some(10));
            assert_eq!(tally.poll(), Some((3, Some(10))));
            Ok::<(), Interruption>(())
        })
    });
    assert_eq!(tally.poll(), Some((10, Some(10))));
}
