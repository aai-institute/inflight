# Listen to a call

This guide hears what an instrumented call reports. For the call as lines a person reads, [log it](crate::guide::how_to::log_a_call) instead.

## Time it or collect its events

[`Timings`](crate::Timings) sums the time spent in each kind of scope, and [`Collect`](crate::Collect) keeps the events you pick. [`Tally`](crate::Tally) makes one count of a call, for a progress bar of your own.

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Collect, Control, Timings};

# let mut blocks = vec![vec![1.0; 4]; 2];
let timings = Timings::new();
solve(&mut blocks, Control::new(&(), &timings))?;
let sweeping = timings.totals().get("sweep").copied().unwrap_or_default();

let residuals = Collect::new(|event: &SolveEvent| match event {
    SolveEvent::Step { residual } => Some(*residual),
    SolveEvent::Smoothing(_) => None,
});
solve(&mut blocks, Control::new(&(), &residuals))?;
let residuals = residuals.into_inner();
# assert!(timings.totals().contains_key("sweep"));
# assert_eq!(residuals.len(), 20);
# Ok::<(), SolveError>(())
```

Pair listeners to use several: `&(a, b)`, and `&(a, (b, c))` for more. For one that may be absent, use `let shown: &dyn Listen<S> = bar.as_ref().map_or(&(), |b| b);`.

## Write your own

Implement the methods of [`Listen`](crate::Listen) you need. By default you hear every scope of the call, with the same listener:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Closed, Listen, Reports};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Default)]
pub struct Closes(AtomicU64);

impl<S: Reports> Listen<S> for Closes {
    fn closed(&self, _closed: Closed) {
        self.0.fetch_add(1, Relaxed);
    }
}
# let closes = Closes::default();
# solve(&mut [vec![1.0; 4], vec![1.0; 4]], inflight::Control::listening(&closes)).unwrap();
# assert_eq!(closes.0.into_inner(), 5); // the call, two sweeps, two smoothings
```

## Keep state per scope

[`open`](crate::Listen::open) decides what hears a scope that starts: this listener, nothing, or a fresh child. It is asked for the call's root too, so `Skip` there skips the whole call.

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{Closed, Listen, Opened};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

#[derive(Default)]
pub struct SweepTimer {
    slow: AtomicU64,
}

struct OneSweep<'t> {
    timer: &'t SweepTimer,
}

impl Listen<SolveScope> for SweepTimer {
    fn open(&self, scope: &SolveScope) -> Opened<'_, SolveScope> {
        match scope {
            SolveScope::Solve => Opened::Same,
            SolveScope::Sweep { .. } => Opened::With(Box::new(OneSweep { timer: self })),
            SolveScope::Smoothing(_) => Opened::Skip,
        }
    }
}

impl Listen<SolveScope> for OneSweep<'_> {
    fn closed(&self, closed: Closed) {
        if closed.elapsed > Duration::from_millis(100) {
            self.timer.slow.fetch_add(1, Relaxed);
        }
    }
}
# let timer = SweepTimer::default();
# solve(&mut [vec![1.0; 4]], inflight::Control::listening(&timer)).unwrap();
```

## Wrap another listener

Ask the listener you wrap through [`hear`](crate::hear), which returns the child to wrap, or `None` for `Skip`:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{hear, Closed, Listen, Opened, Reports};

pub struct Quiet<L>(pub L);                        // passes on no events and no progress

impl<S: Reports, L: Listen<S>> Listen<S> for Quiet<L> {
    fn open(&self, scope: &S) -> Opened<'_, S> {
        match hear(&self.0, scope) {
            Some(child) => Opened::With(Box::new(Quiet(child))),
            None => Opened::Skip,
        }
    }
    fn closed(&self, closed: Closed) {
        self.0.closed(closed)
    }
}
# let timings = inflight::Timings::new();
# solve(&mut [vec![1.0; 4]], inflight::Control::listening(&Quiet(&timings))).unwrap();
# assert_eq!(timings.totals().len(), 3);
```
