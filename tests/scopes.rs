//! The tree of scopes a call reports: progress, events, and scopes opened from several threads.

use std::thread;

use inflight::{run, Control, Ended, Interruption, Level, Outcome, Progress, Scope};
mod common;
use common::{AsOne, Named, Recorder, CALL};

#[test]
fn nothing_is_built_for_an_unheard_scope() {
    let outcome = run(Control::default(), CALL, |call: &Scope<'_, Named>| {
        call.within(Named("block"), |block| {
            block.event(Level::Info, || unreachable!("nothing hears this scope"));
            block.check()
        })
    });
    assert_eq!(outcome, Outcome::Completed(()));
}

#[test]
fn a_recorder_keeps_the_tree_in_starting_order() {
    let (recorder, outbox) = Recorder::<Named>::new();
    let outcome = run(Control::new(&(), &recorder), CALL, |call| {
        call.event(Level::Info, || 1);
        for name in ["first", "second"] {
            call.within(Named(name), |block| {
                block.within(Named("run"), |run| {
                    run.count(4, "steps").advance(3);
                    run.event(Level::Info, || 12);
                    Ok(())
                })
            })?;
        }
        Ok(())
    });
    assert_eq!(outcome, Outcome::Completed(()));
    let mut calls = outbox.calls();
    assert_eq!(calls.len(), 1);
    let (root, record) = calls.remove(0);
    assert_eq!(root, CALL, "the call is named by its root");
    assert_eq!(record.events, [1]);
    assert_eq!(record.ended(), Some(Ended::Completed));
    let names: Vec<_> = record.children.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, [Named("first"), Named("second")]);
    let (_, block) = &record.children[1];
    assert_eq!(block.ended(), Some(Ended::Completed));
    let (name, run) = &block.children[0];
    assert_eq!(*name, Named("run"));
    assert_eq!(run.events, [12]);
    assert_eq!(
        run.progress,
        Some(Progress {
            done: 3,
            total: Some(4),
            unit: "steps"
        })
    );
}

// A resumed call counts what its residue had done, then goes on.
#[test]
fn a_resumed_count_goes_on_from_what_was_done() {
    let tally = AsOne::default();
    let _ = run(Control::new(&(), &tally), CALL, |call| {
        call.within(Named("part"), |part| {
            let steps = part.count(1000, "steps");
            steps.advance(500);
            steps.advance(1);
            Ok::<(), Interruption>(())
        })
    });
    assert_eq!(
        tally.progress(),
        [0, 500, 501].map(|done| (done, Some(1000)))
    );
}

#[test]
fn parallel_scopes_each_keep_their_own_record() {
    let (recorder, outbox) = Recorder::<Named>::new();
    let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let _ = run(Control::new(&(), &recorder), CALL, |call| {
        thread::scope(|threads| {
            for (k, name) in names.into_iter().enumerate() {
                threads.spawn(move || {
                    call.within(Named(name), |block| {
                        block.event(Level::Info, || k as u64);
                        block.count(None, "steps").advance(k);
                        Ok::<_, Interruption>(())
                    })
                });
            }
        });
        Ok(())
    });
    let record = outbox.record();
    assert_eq!(record.children.len(), names.len());
    for (Named(name), block) in &record.children {
        let k = names.iter().position(|n| n == name).expect("one of ours") as u64;
        assert_eq!(block.events, [k]);
        assert_eq!(block.progress.map(|p| p.done), Some(k));
        assert_eq!(block.ended(), Some(Ended::Completed));
    }
}

// Each block advances the call's count from its own thread, while its own scope is open.
#[test]
fn parallel_advances_end_at_their_total() {
    const BLOCKS: usize = 8;
    for _ in 0..2000 {
        let (recorder, outbox) = Recorder::<Named>::new();
        let _ = run(Control::new(&(), &recorder), CALL, |call| {
            let blocks = call.count(BLOCKS, "blocks");
            thread::scope(|threads| {
                for _ in 0..BLOCKS {
                    threads.spawn(|| {
                        call.within(Named("block"), |block| {
                            blocks.advance(1);
                            block.check()
                        })
                    });
                }
            });
            Ok(())
        });
        let progress = outbox.record().progress;
        assert_eq!(
            progress,
            Some(Progress {
                done: BLOCKS as u64,
                total: Some(BLOCKS as u64),
                unit: "blocks"
            })
        );
    }
}
