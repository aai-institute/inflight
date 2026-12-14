use inflight::{try_run, Control, Flag, Interruption, Outcome, Reports, Within};
mod common;

// --- (1) a resumable solver: the iterate must come back on an interruption ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SolveScope {
    Call,
    Solve,
}
impl Reports for SolveScope {
    type Event = u64;
    fn name(&self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Solve => "solve",
        }
    }
}

// --- (3) an outer algorithm calls an inner one with a fallible error ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outer {
    Call,
    Inner,
}
impl Reports for Outer {
    type Event = OuterEvent;
    fn name(&self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Inner => "inner",
        }
    }
}
#[derive(Debug)]
struct OuterEvent;
impl Within<SolveScope> for Outer {
    fn scope(_: &SolveScope) -> Self {
        Outer::Inner
    }
    fn event(_: &u64) -> Option<OuterEvent> {
        Some(OuterEvent)
    }
}

#[derive(Debug, PartialEq)]
enum InnerError {
    Diverged,
    Interrupted(Interruption),
}
impl From<Interruption> for InnerError {
    fn from(reason: Interruption) -> Self {
        Self::Interrupted(reason)
    }
}

fn inner(n: u64, control: Control<'_, SolveScope>) -> Result<Outcome<u64>, InnerError> {
    try_run(control, SolveScope::Call, |call| {
        call.within(SolveScope::Solve, |solve| {
            for k in 0..n {
                solve.event(|| k);
                solve.check()?;
            }
            match n {
                0 => Err(InnerError::Diverged),
                _ => Ok(n),
            }
        })
    })
}

#[derive(Debug, PartialEq)]
enum OuterError {
    Inner(InnerError),
    Interrupted(Interruption),
}
impl From<Interruption> for OuterError {
    fn from(reason: Interruption) -> Self {
        Self::Interrupted(reason)
    }
}

// Today: an inner outcome is matched by hand to carry its interruption out.
fn outer_today(control: Control<'_, Outer>) -> Result<Outcome<u64>, OuterError> {
    try_run(control, Outer::Call, |call| {
        let n = call
            .nest(|n| inner(3, n))
            .map_err(OuterError::Inner)?
            .into_result()?;
        call.check()?;
        Ok(n)
    })
}

#[test]
fn an_inner_interruption_interrupts_the_outer_call() {
    let flag = Flag::new();
    flag.raise(Interruption::Requested);
    let outcome = outer_today(Control::new(&flag, &())).unwrap();
    assert!(matches!(
        outcome,
        Outcome::Interrupted {
            reason: Interruption::Requested,
            ..
        }
    ));
    assert_eq!(
        outer_today(Control::default()).unwrap(),
        Outcome::Completed(3)
    );
}

impl inflight::Interrupting for InnerError {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Self::Interrupted(reason) => Some(*reason),
            Self::Diverged => None,
        }
    }
}

impl inflight::Interrupting for OuterError {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Self::Interrupted(reason) => Some(*reason),
            Self::Inner(error) => error.interruption(),
        }
    }
}
