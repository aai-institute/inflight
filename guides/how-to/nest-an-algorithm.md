# Call another instrumented algorithm

This guide runs an instrumented algorithm inside yours, so that one `Control` interrupts both and one listener hears both. The inner algorithm takes a `Control` of *its* vocabulary. Say once how its scopes and events read in yours, with [`Nests`](crate::Nests), then hand it the control [`nest`](crate::Scope::nest) makes:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
# #[derive(Clone, Debug)]
# pub enum SolveScope { Solve, Smoothing(SmoothScope) }
# #[derive(Clone, Debug)]
# pub enum SolveEvent { Smoothing(SmoothEvent) }
# impl inflight::Reports for SolveScope {
#     type Event = SolveEvent;
#     fn name(&self) -> &'static str { "solve" }
# }
use inflight::Level;

impl inflight::Nests<SmoothScope> for SolveScope {
    fn scope(inner: &SmoothScope) -> Self {
        Self::Smoothing(inner.clone())
    }
    fn event(inner: &SmoothEvent) -> SolveEvent {
        SolveEvent::Smoothing(inner.clone())
    }
    fn event_level(inner: Level) -> Level {
        match inner {
            Level::Warn => Level::Warn,                  // still something the caller should know
            _ => Level::Trace,                           // the rest sits below your phases
        }
    }
}

# let x = &mut [1.0];
# let smoothings = inflight::Collect::new(|event: &SolveEvent| Some(event.clone()));
# let control = inflight::Control::listening(&smoothings);
# let outcome = inflight::run(control, SolveScope::Solve, |call| {
call.nest(|control| smooth(x, control).into_result())?;
# Ok(())
# });
# assert_eq!(outcome, inflight::Outcome::Completed(()));
# assert_eq!(smoothings.into_inner().len(), 1);
```

The inner call's root opens a scope inside yours, and its scopes and events join your tree beneath it. The impl lives on your type, so it works for another crate's algorithm too.

- **The inner call is your scope's own work:** use [`nest_inline`](crate::Scope::nest_inline). Its root opens no scope, and what it counts and reports is your scope's.
- **A part of your own code is written in another vocabulary:** use [`nest_as`](crate::Scope::nest_as).
- **The inner call needs a limit of its own:** pair `control.interrupt()` with your token. When only that token interrupts it, handle the interruption and go on, or pass it out with `?` and end your call too.
