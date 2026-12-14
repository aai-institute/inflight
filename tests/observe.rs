use std::sync::atomic::{AtomicU32, Ordering};

use inflight::{run, Collect, Control, Interruption, Outcome, Reports, Rule, Timings};
mod common;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Named(&'static str);

impl Reports for Named {
    type Event = Vec<u32>;
    fn name(&self) -> &'static str {
        self.0
    }
}

const CALL: Named = Named("call");

#[test]
fn a_rule_hears_inside_every_scope_by_default_and_its_interruption_holds() {
    let heard = AtomicU32::new(0);
    let budget = Rule::new("budget", |_: &Vec<u32>| {
        heard.fetch_add(1, Ordering::Relaxed) + 1 >= 2
    });
    let outcome = run(Control::new(&budget, &budget), CALL, |call| {
        call.within(Named("first"), |first| {
            first.event(Vec::new);
            first.check()?;
            first.event(Vec::new);
            first.check()
        })?;
        panic!("the second event interrupted the call");
        #[allow(unreachable_code)]
        Ok(())
    });
    assert_eq!(budget.interruption(), Interruption::Rule("budget"));
    assert_eq!(
        outcome,
        Outcome::Interrupted {
            reason: budget.interruption(),
            residue: ()
        }
    );
}

#[test]
fn timings_sum_each_kind_of_scope_under_its_name() {
    let timings = Timings::new();
    run(Control::new(&(), &timings), CALL, |call| {
        for _ in 0..2 {
            call.within(Named("block"), |block| {
                block.within(Named("run"), |_| Ok::<_, Interruption>(()))
            })?;
        }
        Ok(())
    });
    let totals = timings.totals();
    let names: Vec<_> = totals.keys().copied().collect();
    assert_eq!(names, ["block", "call", "run"]);
    assert!(totals["run"] <= totals["block"]);
    assert!(totals["block"] <= totals["call"]);
}

#[test]
fn collect_keeps_the_events_it_picks_from_every_scope() {
    let collect = Collect::new(|event: &Vec<u32>| event.first().copied());
    run(Control::new(&(), &collect), CALL, |call| {
        call.event(|| vec![1]);
        call.within(Named("block"), |block| {
            block.event(Vec::new);
            block.event(|| vec![3, 4]);
            Ok(())
        })
    });
    assert_eq!(collect.into_inner(), [1, 3]);
}
