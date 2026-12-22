# Hand back what an interrupted call leaves

This guide makes a call resumable. Keep its state outside the closure and attach it afterwards: [`holding`](crate::Outcome::holding) makes it the result when the call completes and the residue when it is interrupted.

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Control, Outcome};

pub struct Iterate {
    pub x: f64,
    pub k: u64,
}

pub fn iterate(mut state: Iterate, control: Control<'_, SolveScope>) -> Outcome<Iterate, Iterate> {
    inflight::run(control, SolveScope::Solve, |call| {
        while state.k < 100 {
            state.x /= 2.0;
            state.k += 1;
            let residual = state.x;
            call.trace(|| SolveEvent::Step { residual });
            call.check()?;
        }
        Ok(())
    })
    .holding(state)
}
# let seen = std::sync::atomic::AtomicU64::new(0);
# let cap = inflight::Rule::new("cap", |_: &SolveEvent| {
#     seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 9
# });
# let start = Iterate { x: 1.0, k: 0 };
# let Outcome::Interrupted { residue, .. } = iterate(start, Control::new(&cap, &cap)) else {
#     panic!("the cap interrupts it");
# };
# assert_eq!(residue.k, 10);
# let resumed = iterate(residue, Control::default());
# assert!(matches!(resumed, Outcome::Completed(Iterate { k: 100, .. })));
```

The caller resumes by passing the residue back in: `iterate(residue, control)`. If the resumed call counts its work, advance the count first by what the residue had done.
