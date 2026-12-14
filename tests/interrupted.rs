use inflight::{run_fallible, Control, Flag, Halt, Interruption, Outcome, Reports, Scope};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Solve;
impl Reports for Solve {
    type Event = ();
    fn name(&self) -> &'static str {
        "solve"
    }
}

// The algorithm's own error: no interruption variant anywhere in it.
#[derive(Debug, PartialEq)]
enum Singular {
    At(usize),
}

impl From<Singular> for Halt<Singular> {
    fn from(error: Singular) -> Self {
        Self::Own(error)
    }
}

fn pivot(k: usize) -> Result<(), Singular> {
    match k {
        3 => Err(Singular::At(k)),
        _ => Ok(()),
    }
}

fn eliminate(call: &Scope<'_, Solve>, n: usize) -> Result<usize, Halt<Singular>> {
    for k in 0..n {
        call.check()?;
        pivot(k)?;
    }
    Ok(n)
}

#[test]
fn only_the_algorithms_own_error_comes_out() {
    assert_eq!(
        run_fallible(Control::default(), Solve, |call| eliminate(call, 3)),
        Ok(Outcome::Completed(3))
    );
    assert_eq!(
        run_fallible(Control::default(), Solve, |call| eliminate(call, 5)),
        Err(Singular::At(3))
    );
    let flag = Flag::new();
    flag.raise(Interruption::Requested);
    assert_eq!(
        run_fallible(Control::new(&flag, &()), Solve, |call| eliminate(call, 5)),
        Ok(Outcome::Interrupted {
            reason: Interruption::Requested,
            residue: ()
        })
    );
}

#[test]
fn the_own_error_wins_over_an_interruption_already_latched() {
    let flag = Flag::new();
    let result = run_fallible(
        Control::new(&flag, &()),
        Solve,
        |call: &Scope<'_, Solve>| -> Result<(), _> {
            flag.raise(Interruption::Requested);
            let _ = call.check();
            Err(Halt::Own(Singular::At(0)))
        },
    );
    assert_eq!(result, Err(Singular::At(0)));
}
