# Interrupting and listening

A caller builds one `Control` and lends it to an instrumented call: the tokens that may interrupt it, and the listeners that hear what it reports, each owned or borrowed.

```rust
let control = Control::new()
    .interruptible_by(&cancel)
    .interruptible_by(deadline)
    .observed_by(&bar)
    .observed_by(&log);
solve(&mut blocks, &control)
```

The call takes it as a `ControlRef`, the same two halves borrowed: `ControlRef::new(&tokens, &listeners)` is that form made by hand, pairs `(a, b)` combining either half.

The two halves are separate on purpose:

- **Listeners never interrupt.** A caller can pass a deadline without a listener, or a progress bar without a deadline, and a listener cannot cut a call short by accident.
- **An interruption is imposed from outside.** A solver's own ending, such as a tolerance met, stays in the solver's vocabulary; `Interruption` names only what the caller imposed.

## Interruption tokens

Implement `Interrupt`, one method:

| Method | Called | Returns |
|---|---|---|
| `check(&self) -> ControlFlow<Interruption>` | at each safe point | `Break(reason)` to interrupt the call there |

Ready-made:

| Token | Interrupts |
|---|---|
| `()` | never |
| `Flag` | with the reason it was raised with (`flag.raise(Interruption::Requested)`, or `Interruption::Signal` from `interruptible`) |
| `Deadline::after(d)`, `Deadline::at(t)` | with `Interruption::Deadline` |
| `(a, b)` | when either does; `a` is asked first |

`&t` and `Box<dyn Interrupt>` are tokens too.

## Listeners

Implement `Listen<S>`, where `S` is the algorithm's scope enum, and only the methods you need. All of them have defaults.

| Method | Called | Default |
|---|---|---|
| `event(&self, level: Level, event: &S::Event)` | for each event it hears | ignores it |
| `hears(&self, level: Level) -> bool` | before an event is built | `true` |
| `progress(&self, progress: Progress)` | when a scope reports progress | ignores it |
| `converge(&self, convergence: Convergence)` | when a scope reports how close it is | ignores it |
| `closed(&self, closed: Closed)` | once, when a scope ends | ignores it |
| `open(&self, scope: &S) -> Opened<'_, S>` | when a scope starts, the call's root included | `Opened::Same` |

Ready-made:

| Listener | Hears |
|---|---|
| `()` | nothing |
| `Timings::new()` | the time spent in each kind of scope; `totals()` maps each `Reports::name` to its summed time |
| `Collect::new(\|event\| ..)` | the events its closure picks, as it maps them; `into_inner()` hands them over in order |
| `Tally::summing(\|scope\| ..)`, `Tally::new()` | one count over the call: the summed progress of the scopes it picks, or the call's by the log's rule (its own progress, else its parts' summed); `.with_total(total)` states the total; `.on_progress(\|done, total\| ..)` hands each count that moved to a closure on the reporting thread, else `poll()` reads it |
| `log::Log::new(sink, threshold, bars)` | the call as a log, the lines at or above `threshold`, into a `log::Sink`; see [the log](#the-log) |

```rust
let timings = Timings::new();
solve(&mut blocks, &Control::new().observed_by(&timings))?;
let sweeping = timings.totals().get("sweep").copied().unwrap_or_default();

let residuals = Collect::new(|event: &SolveEvent| match event {
    SolveEvent::Step { residual } => Some(*residual),
    SolveEvent::Smoothing(_) => None,
});
solve(&mut blocks, &Control::new().observed_by(&residuals))?;
let residuals = residuals.into_inner();
```

Scopes that run at once each add their own time to `Timings`, so a sum may exceed the call's.

## A rule on what the call reports

A rule listens, decides, and interrupts at the next safe point. `Rule` is one value that does both: pass it as both halves.

```rust
let seen = AtomicU64::new(0);
let cap = Rule::new("fill cap", |event: &SolveEvent| {
    matches!(event, SolveEvent::Step { .. }) && seen.fetch_add(1, Relaxed) >= budget
});
match solve(&mut blocks, &Control::new().interruptible_by(&cap).observed_by(&cap)) {
    Ok(Outcome::Interrupted { reason, .. }) if reason == cap.interruption() => ..,
    ..
}
```

It interrupts with `Interruption::Rule(name)`, so a caller can tell it from a cancel. Its closure only decides: only the algorithm knows where ending is safe, and it asks at its next safe point.

## A rule per scope

A rule that keeps state per scope is a listener that hands each scope a fresh child in `open`, and a `Flag` the children raise; one scope's verdict interrupts the whole call. Keep such rules to what the caller decides, as a budget or patience; a solver's own convergence test is its own ending, not an interruption:

```rust
impl Interrupt for Stagnation {
    fn check(&self) -> ControlFlow<Interruption> {
        self.flag.check()
    }
}

impl Listen<SolveScope> for Stagnation {
    // Each scope converges on its own, so each gets a fresh count.
    fn open(&self, _scope: &SolveScope) -> Opened<'_, SolveScope> {
        Opened::With(Box::new(Patience { rule: self, best: Mutex::new((f64::INFINITY, 0)) }))
    }
}

impl Listen<SolveScope> for Patience<'_> {
    fn open(&self, scope: &SolveScope) -> Opened<'_, SolveScope> {
        self.rule.open(scope)
    }
    fn event(&self, _level: Level, event: &SolveEvent) {
        if let SolveEvent::Step { residual } = *event {
            let mut best = self.best.lock().unwrap();
            *best = match residual < best.0 {
                true => (residual, 0),
                false => (best.0, best.1 + 1),
            };
            if best.1 >= self.rule.patience {
                self.rule.flag.raise(Stagnation::INTERRUPTION);
            }
        }
    }
}
```

Add it as both halves too: `Control::new().interruptible_by(&stagnation).observed_by(&stagnation)`. Publish its reason as an `INTERRUPTION` constant, `Interruption::Rule("stagnation")`.

## A listener

Implement `event`, `progress` or `closed`. By default you hear every scope of the call, with the same listener:

```rust
#[derive(Default)]
pub struct Closes(AtomicU64);

impl<S: Reports> Listen<S> for Closes {
    fn closed(&self, _closed: Closed) {
        self.0.fetch_add(1, Relaxed);
    }
}
```

## State per scope

`open` decides what hears a scope that starts. It is asked for the call's root too, so `Skip` there skips the whole call.

| `open` returns | Meaning |
|---|---|
| `Opened::Same` | This listener hears it, as it hears its parent. The default. |
| `Opened::Skip` | Nothing of yours hears it, nor anything inside it. |
| `Opened::With(Box::new(child))` | `child`, a fresh listener, hears it and everything inside it. |

```rust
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
```

## Wrapping another listener

A wrapper decides what hears a child by asking the listener it wraps through `hear`, which returns `None` for `Skip` and the child to wrap otherwise:

```rust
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
```

## Combining and reusing

- `&(a, b)` passes two listeners; both hear everything, `a` first. Nest pairs for more: `&(a, (b, c))`. Tokens pair the same way.
- `&l` and `Box<dyn Listen<S>>` are listeners too. An optional listener: `let shown: &dyn Listen<S> = bar.as_ref().map_or(&(), |b| b);`

## The log

A log is a listener that writes a call as a person reads it: each scope opening with its wording (`Display`), the events inside indented beneath, each scope closing with how it ended and its time. A threshold keeps the lines at or above a `Level`; the scopes it hides pass their events up to the nearest one it shows.

```rust
struct Stderr;

impl log::Sink for Stderr {
    fn record(&self, record: log::Record) {
        eprintln!("{record}");                     // indented, "sweep done in 1.2 ms"
    }
}

let log = log::Log::new(Arc::new(Stderr), Level::Info, false);
solve(&mut blocks, &Control::new().observed_by(&log))?;
```

- **Lines never interleave.** Lines from the thread that opened the call are written as they happen. A scope opened on another thread, or beside a sibling still open, is held and written whole as it closes.
- **Bars.** With `bars`, each scope at `Info` that has a reading gets a bar: the sink hears `Bar::Opened` with the scope's name, which labels the bar under the line that words the scope, then its readings, and `Bar::Closed`. A scope's reading is its own count once it reports one, else the convergence reported in it or rising from an open part, else its parts' counts summed, a part being a child at a finer level. A count draws a share and the time left at the whole count's pace; a convergence draws the way from its first estimate to `tol` on a log scale, and may go back.
- **`tracing`.** With the `tracing` feature, `log::Spans::new(target)` reports the call as `tracing` spans and events at their levels, its scopes' readings as span fields; with `console`, `log::console()` draws them on stderr as the log, with bars on a terminal. Filter the registry, not the layer alone.

## Python

`interruptible(py, |signal| ..)` hands the work a `Flag` that a signal raises: pass it as a token. `interruptible_with(py, on_wake, work)` runs `on_wake` on the main thread at every signal check, and `ProgressCallback::report(py)` there hands the call's progress to a Python callable; see the README.

## Rules that hold

- **Every method takes `&self` and may be called from several threads at once.** Keep state in atomics or behind a mutex; `Interrupt` and `Listen` require `Sync`.
- **A token is asked once per safe point.** The first interruption holds for the rest of the call.
- **`closed` is called once per scope you heard open, last.** It still comes if your neighbour in a pair panics in its `open` or `closed`.
- **Events one thread reports arrive in the order it reported them.** Events from several threads, into one scope or into scopes running in parallel, interleave and may arrive at once: give an event the identity it needs (a block, a column) to be put in order. Progress through one scope's `advance` is counted in order.
- **A panic in your listener or token** propagates like a panic in the algorithm. If one happens while another panic is already unwinding, inflight swallows the second so that the process does not abort.
