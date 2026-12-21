//! A scope's count and convergence handles, and its events by level.

use std::sync::Mutex;

use inflight::{run, try_run, Control, Convergence, Level, Listen, Outcome, Progress};
mod common;
use common::{AsOne, Failure, Named, CALL};

/// Every report of the scopes it hears, as one line each, in order.
#[derive(Default)]
struct Lines(Mutex<Vec<String>>);

impl Lines {
    fn heard(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
    fn push(&self, line: String) {
        self.0.lock().unwrap().push(line);
    }
}

impl Listen<Named> for Lines {
    fn counting(&self, unit: &'static str) {
        self.push(format!("counting {unit}"));
    }
    fn progress(&self, Progress { done, total }: Progress) {
        self.push(format!("{done} of {total:?}"));
    }
    fn converge(&self, Convergence { estimate, tol }: Convergence) {
        self.push(format!("{estimate:e} to {tol:e}"));
    }
    fn hears(&self, level: Level) -> bool {
        level <= Level::Debug
    }
    fn event(&self, level: Level, event: &u64) {
        self.push(format!("{level:?} {event}"));
    }
}

#[test]
fn a_count_states_its_unit_and_total_as_it_opens() {
    let lines = Lines::default();
    let outcome = run(Control::listening(&lines), CALL, |call| {
        let blocks = call.count(3, "blocks");
        blocks.advance(2);
        blocks.complete();
        Ok(())
    });
    assert_eq!(outcome, Outcome::Completed(()));
    assert_eq!(
        lines.heard(),
        [
            "counting blocks",
            "0 of Some(3)",
            "2 of Some(3)",
            "3 of Some(3)"
        ]
    );
}

#[test]
fn a_part_counts_as_one_unit_once_it_completes() {
    let heard = AsOne::default();
    let failed = try_run(Control::listening(&heard), CALL, |call| {
        let blocks = call.count(2, "blocks");
        blocks.within(Named("block"), |block| block.check())?;
        blocks.within(Named("block"), |_| Err::<(), _>(Failure::Bad))
    });
    assert_eq!(failed, Err(Failure::Bad));
    assert_eq!(heard.progress(), [(0, Some(2)), (1, Some(2))]);
}

#[test]
fn a_target_reports_each_estimate_against_its_tolerance() {
    let lines = Lines::default();
    let _ = run(Control::listening(&lines), CALL, |call| {
        let target = call.converge(1e-8);
        [1e-2, 1e-5].into_iter().for_each(|e| target.estimate(e));
        Ok(())
    });
    assert_eq!(lines.heard(), ["1e-2 to 1e-8", "1e-5 to 1e-8"]);
}

#[test]
fn an_event_is_heard_at_the_level_its_method_names() {
    let lines = Lines::default();
    let _ = run(Control::listening(&lines), CALL, |call| {
        call.warn(|| 1);
        call.info(|| 2);
        call.debug(|| 3);
        call.trace(|| unreachable!("nothing hears trace"));
        Ok(())
    });
    assert_eq!(lines.heard(), ["Warn 1", "Info 2", "Debug 3"]);
}

/// Hears each scope, and says nothing of events.
struct Counts;
impl Listen<Named> for Counts {}

#[test]
fn an_event_is_built_only_for_a_listener_that_says_it_hears_its_level() {
    let _ = run(Control::listening(&Counts), CALL, |call| {
        assert!(!call.hears(Level::Warn));
        call.warn(|| unreachable!("nothing hears an event"));
        Ok(())
    });
    let lines = Lines::default();
    let _ = run(Control::new(&(), &(Counts, &lines)), CALL, |call| {
        assert!(!call.hears(Level::Trace));
        call.debug(|| 3);
        call.trace(|| unreachable!("nothing hears trace"));
        Ok(())
    });
    assert_eq!(lines.heard(), ["Debug 3"]);
}

#[test]
fn a_count_of_an_unknown_total_ends_at_what_it_counted() {
    let heard = AsOne::default();
    let _ = run(Control::listening(&heard), CALL, |call| {
        let rows = call.count(None, "rows");
        rows.advance(3);
        rows.complete();
        Ok(())
    });
    assert_eq!(heard.progress(), [(0, None), (3, None), (3, Some(3))]);
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "count rows in a part of its own")]
fn a_second_count_of_a_scope_is_caught_in_debug_builds() {
    let _ = run(Control::default(), CALL, |call| {
        call.count(2, "columns").advance(1);
        call.count(3, "rows").advance(1);
        Ok(())
    });
}
