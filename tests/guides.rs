//! The guides' solver, tested where an example can't show it; the guides' own examples run as
//! doctests, from `src/guide.rs`.

use inflight::{run, Control, Outcome, Progress};

mod common;
#[path = "../guides/solver.rs"]
mod solver;
use common::{Recorded, Recorder};
use solver::{solve, SmoothEvent, SmoothScope, SolveEvent, SolveScope};

pub fn solve_parallel(blocks: &mut [Vec<f64>], control: Control<'_, SolveScope>) -> Outcome<()> {
    run(control, SolveScope::Solve, |call| {
        let sweeps = call.count(blocks.len(), "blocks");
        std::thread::scope(|threads| {
            let handles: Vec<_> = blocks
                .iter_mut()
                .enumerate()
                .map(|(block, x)| {
                    threads.spawn(move || {
                        sweeps.within(SolveScope::Sweep { block }, |sweep| {
                            x.iter_mut().for_each(|v| *v *= 0.5);
                            sweep.check()
                        })
                    })
                })
                .collect();
            handles.into_iter().try_for_each(|h| h.join().unwrap())
        })
    })
}

#[test]
fn a_nested_call_joins_the_tree() {
    let (forward, outbox) = Recorder::<SolveScope>::new();
    let mut blocks = vec![vec![1.0; 4]; 1];
    assert!(solve(&mut blocks, Control::new(&(), &forward)).is_ok());
    let record: Recorded<SolveScope> = outbox.record();
    let scopes: Vec<_> = record.children.iter().map(|(scope, _)| scope).collect();
    assert_eq!(
        scopes,
        [
            &SolveScope::Sweep { block: 0 },
            &SolveScope::Smoothing(SmoothScope::Pass)
        ]
    );
    assert_eq!(
        record.children[1].1.events,
        [SolveEvent::Smoothing(SmoothEvent::Swept)]
    );
}

#[test]
fn parallel_blocks_report_ordered_progress() {
    let (forward, outbox) = Recorder::<SolveScope>::new();
    let mut blocks = vec![vec![1.0; 4]; 8];
    assert_eq!(
        solve_parallel(&mut blocks, Control::new(&(), &forward)),
        Outcome::Completed(())
    );
    let record: Recorded<SolveScope> = outbox.record();
    assert_eq!(
        record.progress,
        Some(Progress {
            done: 8,
            total: Some(8),
            unit: "blocks"
        })
    );
    assert_eq!(record.children.len(), 8);
}
