use std::fmt::Debug;

use inflight::{run, Control, Flag, Interruption, Outcome, Reports, Scope, Within};
mod common;
use common::{Message, Recorder};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Solve;
impl Reports for Solve {
    type Event = u64;
    fn name(&self) -> &'static str {
        "solve"
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Sweep;
impl Reports for Sweep {
    type Event = f64;
    fn name(&self) -> &'static str {
        "sweep"
    }
}

fn solve(control: Control<'_, Solve>) -> Outcome<u64> {
    run(control, Solve, |solve| {
        (0..4).try_for_each(|k| {
            solve.event(|| k);
            solve.check()
        })?;
        Ok(4)
    })
}

fn sweep(control: Control<'_, Sweep>) -> Outcome<()> {
    run(control, Sweep, |sweep| {
        sweep.event(|| 0.5);
        sweep.check()
    })
}

// An outer vocabulary whose events are a primitive: `From<&u64> for u64` is the identity, so `From` could not map.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Counted {
    Phase,
    Solve,
}
impl Reports for Counted {
    type Event = u64;
    fn name(&self) -> &'static str {
        match self {
            Self::Phase => "phase",
            Self::Solve => "solve",
        }
    }
}
impl Within<Solve> for Counted {
    fn scope(_: &Solve) -> Self {
        Counted::Solve
    }
    fn event(k: &u64) -> Option<u64> {
        (k % 2 == 0).then_some(k * 10)
    }
}

#[test]
fn a_nest_maps_and_drops_events_of_a_primitive_type() {
    let (recorder, outbox) = Recorder::<Counted>::new();
    let outcome = run(
        Control::new(&(), &recorder),
        Counted::Phase,
        |call: &Scope<'_, Counted>| call.nest(|n| solve(n).into_result()),
    );
    assert_eq!(outcome, Outcome::Completed(4));
    let phase = outbox.record();
    let (scope, solve) = &phase.children[0];
    assert_eq!((*scope, &solve.events[..]), (Counted::Solve, &[0, 20][..]));
}

// One message vocabulary a library owner's sink hears every algorithm in.
#[derive(Debug, PartialEq)]
struct Said(String);
impl Reports for Said {
    type Event = String;
    fn name(&self) -> &'static str {
        "said"
    }
}
impl<S: Reports + Debug> Within<S> for Said
where
    S::Event: Debug,
{
    fn scope(scope: &S) -> Self {
        Said(format!("{scope:?}"))
    }
    fn event(event: &S::Event) -> Option<String> {
        Some(format!("{event:?}"))
    }
}

#[test]
fn one_forward_hears_two_vocabularies_with_distinct_ids() {
    let (forward, outbox) = Recorder::<Said>::new();
    solve(Control::new(&(), &forward))
        .completed()
        .expect("never interrupted");
    sweep(Control::new(&(), &forward))
        .completed()
        .expect("never interrupted");
    let mut opened = Vec::new();
    outbox
        .drain(|message| {
            if let Message::Opened { id, scope, .. } = message {
                opened.push((id, scope.0));
            }
            Ok::<_, Interruption>(())
        })
        .unwrap();
    assert_eq!(opened, [(1, "Solve".into()), (2, "Sweep".into())]);
}

fn counted(solve: &Scope<'_, Solve>, flag: &Flag) -> Result<u64, Interruption> {
    for k in 0..4 {
        solve.event(|| k);
        if k == 2 {
            flag.raise(Interruption::Requested);
        }
        solve.check()?;
    }
    Ok(4)
}

#[test]
fn a_part_in_another_vocabulary_is_one_call() {
    let (recorder, outbox) = Recorder::<Counted>::new();
    let flag = Flag::new();
    let outcome = run(
        Control::new(&flag, &recorder),
        Counted::Phase,
        |call: &Scope<'_, Counted>| call.within_as(Solve, |solve| counted(solve, &flag)),
    );
    assert_eq!(
        outcome,
        Outcome::Interrupted {
            reason: Interruption::Requested,
            residue: ()
        }
    );
    let phase = outbox.record();
    let (scope, solve) = &phase.children[0];
    assert_eq!((*scope, &solve.events[..]), (Counted::Solve, &[0, 20][..]));
}
