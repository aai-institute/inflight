# Log a call

This guide writes an instrumented call as lines a person reads: each scope opening with its wording, the events inside indented beneath, each scope closing with how it ended and its time. The scopes a threshold hides pass their events up to the nearest one it shows.

## In Rust

Give a [`Log`](crate::log::Log) a [`Sink`](crate::log::Sink) of your own:

```rust
# mod solver { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/guides/solver.rs")); }
# use solver::*;
use inflight::{log, Control, Level};
use std::sync::Arc;

struct Stderr;

impl log::Sink for Stderr {
    fn record(&self, record: log::Record) {
        eprintln!("{record}");                     // indented, "sweep done in 1.2 ms"
    }
}

# let mut blocks = vec![vec![1.0; 4]; 2];
let log = log::Log::new(Arc::new(Stderr), Level::Debug, false);
solve(&mut blocks, Control::listening(&log))?;
# Ok::<(), SolveError>(())
```

- **For progress bars,** pass `true` for `bars`. The sink then hears a [`Bar`](crate::log::Bar) as each shown scope opens, counts or converges, and closes. Nothing is summed: a scope that reports neither has a row that shows only how long it has run.
- **For `tracing`,** turn on the `tracing` feature and listen with `log::Spans::new(target)`, which reports the call as spans and events at their levels.

## In Python

With the `pyo3` feature, `logged(py, logger, timeout, work)` sends the lines to a Python logger, draws the rows with tqdm, and interrupts the work on Ctrl-C and after `timeout`. For work under Ctrl-C alone, `interruptible(py, |signal| ..)` hands it a `Flag` to pass as a token. The [README](https://github.com/aai-institute/inflight#python-pyo3-feature) has both.
