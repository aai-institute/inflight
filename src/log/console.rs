//! A `tracing` layer that draws the log [`Spans`](super::Spans) reports: lines on stderr, laid out
//! by depth with each scope's time, a worker thread's scopes written whole, and, on a terminal,
//! bars kept below the lines.

use std::fmt;
use std::io::{IsTerminal, Write};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record as Values};
use tracing::{Event, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

use super::drawing::{Bars, Label, Shape, Step};
use super::spans::{EVENT, EVENT_FIELDS, SPAN_FIELDS};
use super::{Bar, Core, Line, Node, Record, Sink, STEPS};
use crate::count::Reading;
use crate::observe::{lock, Closed, Convergence, Ended, Level, Progress};
use crate::Interruption;

/// A count's bar: its scope's name, the share done, and the time spent and left.
const COUNT_FORMAT: &str = "{msg}: {percent:>3}%|{wide_bar}| [{elapsed}<{eta}]";
/// A count's bar while its total is unknown.
const OPEN_COUNT_FORMAT: &str = "{msg}: {pos} [{elapsed}]";
/// A convergence's bar: its estimate's way to `tol` on a log scale, the estimate, no time left.
const CONVERGENCE_FORMAT: &str = "{msg}: {percent:>3}%|{wide_bar}| {prefix} [{elapsed}]";

/// The console: a layer that writes the log of every instrumented call to stderr, with bars on a
/// terminal. Add it to a registry whose filter, applied to the registry and not to this layer
/// alone, names the libraries and their levels:
///
/// ```no_run
/// use tracing_subscriber::{filter::Targets, prelude::*};
///
/// let filter = Targets::new().with_target("within", tracing::Level::INFO);
/// tracing_subscriber::registry().with(filter).with(inflight::log::console()).init();
/// ```
///
/// A filter on this layer alone hides a dropped scope's events from it, since `tracing` places an
/// event under its parent span only where the layer sees that span.
pub struct Console {
    terminal: Arc<Terminal>,
}

/// The console, on stderr; bars where stderr is a terminal.
#[must_use]
pub fn console() -> Console {
    let bars = std::io::stderr().is_terminal();
    Console {
        terminal: Arc::new(Terminal {
            multi: bars.then(|| MultiProgress::with_draw_target(ProgressDrawTarget::stderr())),
            bars: Mutex::default(),
            #[cfg(test)]
            written: None,
        }),
    }
}

impl fmt::Debug for Console {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Console")
            .field("bars", &self.terminal.multi.is_some())
            .finish_non_exhaustive()
    }
}

// A scope's span, as the console keeps it.
struct Scope {
    node: Arc<Node<'static>>,
    opened: Instant,
    ended: Mutex<Option<Ended>>,
}

fn ours(meta: &Metadata<'_>) -> bool {
    meta.is_span() && declares(meta, SPAN_FIELDS)
}

// Whether `meta` declares exactly the fields `names`, in order.
fn declares(meta: &Metadata<'_>, names: &[&str]) -> bool {
    let declared = meta.fields().iter().map(|field| field.name());
    declared.eq(names.iter().copied())
}

// An event `Spans` reported, as against one of the application's own.
fn our_event(meta: &Metadata<'_>) -> bool {
    meta.is_event() && meta.name() == EVENT && declares(meta, EVENT_FIELDS)
}

const fn level(level: tracing::Level) -> Level {
    match level {
        tracing::Level::ERROR | tracing::Level::WARN => Level::Warn,
        tracing::Level::INFO => Level::Info,
        tracing::Level::DEBUG => Level::Debug,
        tracing::Level::TRACE => Level::Trace,
    }
}

impl<S> Layer<S> for Console
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let meta = attrs.metadata();
        if !ours(meta) {
            return;
        }
        let Some(span) = ctx.span(id) else { return };
        let mut text = Text::default();
        attrs.record(&mut text);
        let level = level(*meta.level());
        let parent = span.scope().skip(1).find_map(|ancestor| {
            ancestor
                .extensions()
                .get::<Scope>()
                .map(|scope| Arc::clone(&scope.node))
        });
        let node = match parent {
            Some(parent) => parent.child(level, meta.name(), || text.0),
            None => {
                let sink: Arc<dyn Sink> = Arc::clone(&self.terminal) as Arc<dyn Sink>;
                let bars = self.terminal.multi.is_some();
                let core = Core::new(sink, Level::Trace, bars);
                Node::root(&core, level, meta.name(), || text.0)
            }
        };
        span.extensions_mut().insert(Scope {
            node,
            opened: Instant::now(),
            ended: Mutex::default(),
        });
    }

    fn on_record(&self, id: &Id, values: &Values<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let extensions = span.extensions();
        let Some(scope) = extensions.get::<Scope>() else {
            return;
        };
        let mut read = Read::default();
        values.record(&mut read);
        if let Some(ended) = read.ended {
            *lock(&scope.ended) = Some(ended);
        }
        // `Spans` records a reading whole: a count without a total has none.
        scope.node.draw(match (read.done, read.estimate, read.tol) {
            (Some(done), _, _) => Reading::Count(Progress {
                done,
                total: read.total,
            }),
            (None, Some(estimate), Some(tol)) => Reading::Converging(Convergence { estimate, tol }),
            _ => Reading::Nothing,
        });
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let span = ctx.event_span(event);
        let extensions = span.as_ref().map(|span| span.extensions());
        let scope = extensions.as_ref().and_then(|e| e.get::<Scope>());
        if scope.is_none() && !our_event(meta) {
            return;
        }
        let mut text = Text::default();
        event.record(&mut text);
        let level = level(*meta.level());
        match scope {
            Some(scope) => scope.node.event(level, || text.0),
            // The filter keeps none of the scopes it was reported in, a warning under a filter
            // at `WARN`: it stands alone.
            None => self.terminal.record(Record {
                level,
                depth: 0,
                line: Line::Event,
                text: text.0,
            }),
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        let extensions = span.extensions();
        let Some(scope) = extensions.get::<Scope>() else {
            return;
        };
        let ended = lock(&scope.ended).unwrap_or(Ended::Unwound);
        scope.node.closed(Closed {
            name: span.metadata().name(),
            ended,
            elapsed: scope.opened.elapsed(),
        });
    }
}

// A span's `text` or an event's `message`.
#[derive(Default)]
struct Text(String);

impl Visit for Text {
    fn record_str(&mut self, field: &Field, value: &str) {
        if matches!(field.name(), "text" | "message") {
            value.clone_into(&mut self.0);
        }
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if matches!(field.name(), "text" | "message") {
            self.0 = format!("{value:?}");
        }
    }
}

// What a span recorded.
#[derive(Default)]
struct Read {
    done: Option<u64>,
    total: Option<u64>,
    estimate: Option<f64>,
    tol: Option<f64>,
    ended: Option<Ended>,
}

impl Visit for Read {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "done" => self.done = Some(value),
            "total" => self.total = Some(value),
            _ => {}
        }
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        match field.name() {
            "estimate" => self.estimate = Some(value),
            "tol" => self.tol = Some(value),
            _ => {}
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "ended" {
            // The closing line says only that it was interrupted, not why.
            self.ended = [
                Ended::Completed,
                Ended::Interrupted(Interruption::Requested),
                Ended::Failed,
                Ended::Unwound,
            ]
            .into_iter()
            .find(|&ended| super::how(ended) == value);
        }
    }
    fn record_debug(&mut self, _field: &Field, _value: &dyn fmt::Debug) {}
}

// Stderr, and the bars drawn on it.
struct Terminal {
    multi: Option<MultiProgress>,
    bars: Mutex<Bars<ProgressBar>>,
    // A test's lines, instead of stderr.
    #[cfg(test)]
    written: Option<Mutex<Vec<String>>>,
}

impl Sink for Terminal {
    fn record(&self, record: Record) {
        let line = record.to_string();
        let line = match record.level {
            // After the indentation, so the tree stays whole.
            Level::Warn => {
                let text = line.trim_start();
                format!("{}warning: {text}", &line[..line.len() - text.len()])
            }
            _ => line,
        };
        #[cfg(test)]
        if let Some(written) = &self.written {
            lock(written).push(line);
            return;
        }
        match &self.multi {
            // Above the bars.
            Some(multi) => {
                drop(multi.println(line));
                Self::draw_due(multi, &mut lock(&self.bars));
            }
            None => drop(writeln!(std::io::stderr().lock(), "{line}")),
        }
    }

    fn bar(&self, id: u64, bar: Bar) {
        let Some(multi) = &self.multi else { return };
        let mut bars = lock(&self.bars);
        Self::draw_due(multi, &mut bars);
        Self::draw(multi, &mut bars, id, &bar);
    }
}

impl Terminal {
    // The bars whose readings came before their delay, which has passed: nothing ticks here, so
    // they are drawn at the call's next line or reading, whichever scope's it is.
    fn draw_due(multi: &MultiProgress, bars: &mut Bars<ProgressBar>) {
        for (id, bar) in bars.due() {
            Self::draw(multi, bars, id, &bar);
        }
    }

    // One bar's change.
    fn draw(multi: &MultiProgress, bars: &mut Bars<ProgressBar>, id: u64, bar: &Bar) {
        let (drawn, shape) = match bars.change(id, bar) {
            Step::Wait => return,
            Step::Close(drawing) => {
                drawing.finish_and_clear();
                multi.remove(&drawing);
                return;
            }
            Step::Draw { drawn, shape, old } => {
                if let Some(old) = old {
                    old.finish_and_clear();
                    multi.remove(&old);
                }
                (drawn, shape)
            }
        };
        let (drawing, _) = drawn.bar.get_or_insert_with(|| {
            let format = match shape {
                Shape::Count => COUNT_FORMAT,
                Shape::OpenCount => OPEN_COUNT_FORMAT,
                Shape::Converging => CONVERGENCE_FORMAT,
            };
            let style = ProgressStyle::with_template(format).expect("a valid template");
            let drawing = ProgressBar::no_length()
                .with_style(style)
                .with_message(drawn.name)
                .with_elapsed(drawn.opened.elapsed());
            (multi.add(drawing), shape)
        });
        match *bar {
            Bar::Count { done, total } => {
                if let Some(total) = total {
                    drawing.set_length(total);
                }
                drawing.set_position(done);
            }
            Bar::Converging {
                estimate,
                tol,
                share,
            } => {
                drawing.set_length(STEPS);
                drawing.set_prefix(Label { estimate, tol }.to_string());
                drawing.set_position((share * STEPS as f64).round() as u64);
            }
            Bar::Opened { .. } | Bar::Closed => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::filter::Targets;
    use tracing_subscriber::layer::SubscriberExt;

    use indicatif::{MultiProgress, ProgressDrawTarget};

    use super::{Console, Terminal};
    use crate::log::drawing::DELAY;
    use crate::log::{Bar, Spans};
    use crate::observe::lock;
    use crate::{run, ControlRef, Interruption, Level, Reports};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Step {
        Call,
        Part(u32),
        Inner,
    }

    impl fmt::Display for Step {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Call => write!(f, "call on 3 parts"),
                Self::Part(k) => write!(f, "part {k}"),
                Self::Inner => write!(f, "inner"),
            }
        }
    }

    impl Reports for Step {
        type Event = String;
        fn name(&self) -> &'static str {
            match self {
                Self::Call => "call",
                Self::Part(_) => "part",
                Self::Inner => "inner",
            }
        }
        fn level(&self) -> Level {
            match self {
                Self::Call => Level::Info,
                Self::Part(_) => Level::Debug,
                Self::Inner => Level::Trace,
            }
        }
    }

    // The console's lines for one call under a filter at `level` on the test's target.
    fn written(level: tracing::Level) -> Vec<String> {
        let terminal = Arc::new(Terminal {
            multi: None,
            bars: Mutex::default(),
            written: Some(Mutex::default()),
        });
        let console = Console {
            terminal: Arc::clone(&terminal),
        };
        let filter = Targets::new().with_target("inflight-test", level);
        let subscriber = tracing_subscriber::registry().with(filter).with(console);
        tracing::subscriber::with_default(subscriber, || {
            let spans = Spans::new("inflight-test");
            let _ = run(ControlRef::listening(&spans), Step::Call, |call| {
                call.event(Level::Info, || "start".into());
                std::thread::scope(|threads| {
                    for k in 0..3 {
                        threads.spawn(move || {
                            call.within(Step::Part(k), |part| {
                                part.event(Level::Warn, || format!("careful {k}"));
                                part.within(Step::Inner, |inner| {
                                    inner.event(Level::Trace, || format!("iteration {k}"));
                                    Ok::<(), Interruption>(())
                                })
                            })
                        });
                    }
                });
                Ok(())
            });
        });
        let lines = lock(terminal.written.as_ref().unwrap()).clone();
        // Without the time a closing states.
        lines
            .into_iter()
            .map(|l| l.split(" in ").next().unwrap().to_string())
            .collect()
    }

    // Runs `body` under a console that draws bars nowhere; `due` reads the bars whose delay has
    // passed, while their calls are open.
    fn drawing(body: impl FnOnce(&Spans, &dyn Fn() -> Vec<(u64, Bar)>)) {
        let hidden = MultiProgress::with_draw_target(ProgressDrawTarget::hidden());
        let terminal = Arc::new(Terminal {
            multi: Some(hidden),
            bars: Mutex::default(),
            written: Some(Mutex::default()),
        });
        let console = Console {
            terminal: Arc::clone(&terminal),
        };
        let filter = Targets::new().with_target("inflight-test", tracing::Level::INFO);
        let subscriber = tracing_subscriber::registry().with(filter).with(console);
        tracing::subscriber::with_default(subscriber, || {
            body(&Spans::new("inflight-test"), &|| lock(&terminal.bars).due());
        });
    }

    #[test]
    fn two_calls_open_at_once_each_keep_their_own_bar() {
        drawing(|spans, due| {
            let _ = run(ControlRef::listening(spans), Step::Call, |outer| {
                let _ = outer.count(3, "parts");
                run(ControlRef::listening(spans), Step::Call, |inner| {
                    let _ = inner.count(5, "parts");
                    std::thread::sleep(DELAY);
                    let totals: Vec<_> = (due().iter())
                        .map(|(_, bar)| match bar {
                            Bar::Count { total, .. } => *total,
                            _ => None,
                        })
                        .collect();
                    assert_eq!(totals, [Some(3), Some(5)]);
                    Ok::<(), Interruption>(())
                });
                Ok::<(), Interruption>(())
            });
        });
    }

    #[test]
    fn a_count_whose_total_became_unknown_is_drawn_without_one() {
        drawing(|spans, due| {
            let _ = run(ControlRef::listening(spans), Step::Call, |call| {
                call.progress(4, Some(10));
                call.progress(5, None);
                std::thread::sleep(DELAY);
                let (done, total) = (5, None);
                let stated: Vec<_> = due().into_iter().map(|(_, bar)| bar).collect();
                assert_eq!(stated, [Bar::Count { done, total }]);
                Ok::<(), Interruption>(())
            });
        });
    }

    #[test]
    fn the_console_draws_the_tree_of_the_spans_the_filter_keeps() {
        let info = written(tracing::Level::INFO);
        assert_eq!(info[0], "call on 3 parts");
        assert_eq!(info[1], "  start");
        // A dropped part's warning still reaches the call's span.
        let mut warnings = info[2..5].to_vec();
        warnings.sort();
        assert_eq!(
            warnings,
            [
                "  warning: careful 0",
                "  warning: careful 1",
                "  warning: careful 2"
            ]
        );
        assert_eq!(info[5], "call done");
        assert_eq!(info.len(), 6);
    }

    #[test]
    fn a_filter_that_keeps_only_warnings_still_writes_them() {
        let mut warnings = written(tracing::Level::WARN);
        warnings.sort();
        // No span is kept, so each stands alone.
        assert_eq!(
            warnings,
            [
                "warning: careful 0",
                "warning: careful 1",
                "warning: careful 2"
            ]
        );
    }

    #[test]
    fn a_call_s_root_span_sits_in_the_span_its_caller_is_in() {
        type Seen = Arc<Mutex<Vec<(&'static str, Option<&'static str>)>>>;
        // Each new span's name and its parent's.
        struct Parents(Seen);
        impl<S> tracing_subscriber::Layer<S> for Parents
        where
            S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
        {
            fn on_new_span(
                &self,
                _: &tracing::span::Attributes<'_>,
                id: &tracing::span::Id,
                ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let span = ctx.span(id).expect("a new span");
                let parent = span.parent().map(|parent| parent.name());
                lock(&self.0).push((span.name(), parent));
            }
        }
        let seen = Seen::default();
        let subscriber = tracing_subscriber::registry().with(Parents(Arc::clone(&seen)));
        tracing::subscriber::with_default(subscriber, || {
            let request = tracing::info_span!("request");
            let _in = request.enter();
            let spans = Spans::new("inflight-test");
            let _ = run(ControlRef::listening(&spans), Step::Call, |call| {
                call.within(Step::Part(0), |_| Ok::<(), Interruption>(()))
            });
        });
        assert_eq!(
            *lock(&seen),
            [
                ("request", None),
                ("call", Some("request")),
                ("part", Some("call"))
            ]
        );
    }

    #[test]
    fn a_worker_thread_s_scope_comes_out_whole() {
        let trace = written(tracing::Level::TRACE);
        assert_eq!(trace.len(), 2 + 3 * 6 + 1);
        for block in trace[2..trace.len() - 1].chunks(6) {
            let k = block[0].trim().strip_prefix("part ").unwrap();
            assert_eq!(block[1], format!("    warning: careful {k}"));
            assert_eq!(block[2], "    inner");
            assert_eq!(block[3], format!("      iteration {k}"));
            assert_eq!(block[4], "    inner done");
            assert_eq!(block[5], "  part done");
        }
    }
}
