use inflight::{run, Control, Deadline, Flag, Interruption, Outcome, Reports};
use std::time::Duration;

// A library that reports nothing still names its call.
#[derive(Clone, Copy, Debug)]
pub struct Sum;

impl Reports for Sum {
    type Event = ();
    fn name(&self) -> &'static str {
        "sum"
    }
}

pub fn sum(xs: &[f64], control: Control<'_, Sum>) -> Outcome<f64> {
    run(control, Sum, |call| {
        let mut total = 0.0;
        for (k, x) in xs.iter().enumerate() {
            call.check()?;
            call.progress(k as u64 + 1, Some(xs.len() as u64));
            total += x;
        }
        Ok(total)
    })
}

#[test]
fn a_check_only_library_takes_any_control() {
    assert_eq!(
        sum(&[1.0, 2.0], Control::default()),
        Outcome::Completed(3.0)
    );
    let flag = Flag::new();
    flag.raise(Interruption::Requested);
    assert_eq!(
        sum(
            &[1.0],
            Control::new(&(&flag, Deadline::after(Duration::MAX)), &())
        ),
        Outcome::Interrupted {
            reason: Interruption::Requested,
            residue: ()
        }
    );
}
