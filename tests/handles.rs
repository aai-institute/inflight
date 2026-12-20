//! A scope's events by level.

use std::sync::Mutex;

use inflight::{run, Control, Level, Listen};
mod common;
use common::{Named, CALL};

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
    fn hears(&self, level: Level) -> bool {
        level <= Level::Debug
    }
    fn event(&self, level: Level, event: &u64) {
        self.push(format!("{level:?} {event}"));
    }
}

#[test]
fn an_event_is_heard_at_the_level_its_method_names() {
    let lines = Lines::default();
    run(Control::listening(&lines), CALL, |call| {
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
    run(Control::listening(&Counts), CALL, |call| {
        assert!(!call.hears(Level::Warn));
        call.warn(|| unreachable!("nothing hears an event"));
        Ok(())
    });
    let lines = Lines::default();
    run(Control::new(&(), &(Counts, &lines)), CALL, |call| {
        assert!(!call.hears(Level::Trace));
        call.debug(|| 3);
        call.trace(|| unreachable!("nothing hears trace"));
        Ok(())
    });
    assert_eq!(lines.heard(), ["Debug 3"]);
}
