//! A call's scopes and events as `tracing` spans and events, under the library's target, so a
//! subscriber's filter (`RUST_LOG=within=debug`) turns the log on.
//!
//! Each scope is a span named by its [`Reports::name`], at its level, with its wording in the
//! `text` field; each event is an event inside its scope's span, its wording the message. A scope
//! the filter drops has no span, and what it reports goes to its nearest ancestor's. A scope at
//! `Info` or above whose reading moves records it on its span (`done` and `total`, or `estimate`
//! and `tol`), each time its bar would move, and its end in `ended`, for a layer to draw.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tracing::callsite::{self, Callsite, Identifier};
use tracing::field::{FieldSet, Value};
use tracing::metadata::Kind;
use tracing::subscriber::{Interest, NoSubscriber};
use tracing::{dispatcher, Dispatch, Event, Metadata, Span};

use crate::count::{Gauge, Gauged, Reading};
use crate::observe::{lock, Closed, Convergence, Level, Listen, Opened, Progress, Reports};

// A span's fields, in this order.
pub(super) const SPAN_FIELDS: &[&str] = &["text", "done", "total", "estimate", "tol", "ended"];
pub(super) const EVENT_FIELDS: &[&str] = &["message"];
// The name of every event site; `tracing`'s own macros name theirs after the file and line.
pub(super) const EVENT: &str = "event";

/// A call's log as `tracing` spans and events under `target`, a listener: pass it to a plain entry
/// point's call. A call whose subscriber keeps neither its root's span nor any event of `target`
/// opens nothing, and pays one check.
#[derive(Clone, Copy, Debug)]
pub struct Spans {
    target: &'static str,
}

impl Spans {
    /// Under `target`, the library's crate name, which a subscriber's filter names.
    #[must_use]
    pub const fn new(target: &'static str) -> Self {
        Self { target }
    }
}

impl<S> Listen<S> for Spans
where
    S: Reports + Display,
    S::Event: Display,
{
    fn open(&self, root: &S) -> Opened<'_, S> {
        // No subscriber in the process keeps anything: one atomic load.
        if tracing::level_filters::LevelFilter::current()
            == tracing::level_filters::LevelFilter::OFF
        {
            return Opened::Skip;
        }
        // The subscriber where the call starts hears it whole, its worker threads included.
        let dispatch = dispatcher::get_default(Dispatch::clone);
        let events = Site::events(self.target, &dispatch);
        // A subscriber may keep the scopes and no event, as one that times them does.
        let span = Site::span(self.target, root.name(), root.level(), &dispatch);
        if !events.iter().any(|site| site.enabled(&dispatch)) && !span.enabled(&dispatch) {
            return Opened::Skip;
        }
        let call = Call {
            target: self.target,
            events,
            dispatch,
        };
        Opened::With(Box::new(Node::new(Arc::new(call), None, root)))
    }
}

// What a call's scopes share.
struct Call {
    target: &'static str,
    // The event sites, one per level, looked up once.
    events: [&'static Site; 4],
    dispatch: Dispatch,
}

// A scope as `Spans` hears it.
struct Node<'p> {
    call: Arc<Call>,
    // Its own span; disabled where the filter drops the scope.
    span: Span,
    level: Level,
    gauge: Gauge,
    parent: Option<&'p Node<'p>>,
    counts: bool,
    // Where its bar last stood, as recorded: its reading moves the span only when this moves.
    recorded: Mutex<Option<Stand>>,
}

// Where a bar stands, as coarse as a bar draws it.
#[derive(Clone, Copy, PartialEq)]
enum Stand {
    Count(u64, Option<u64>),
    Converging { first: f64, step: u64 },
}

impl<'p> Node<'p> {
    fn new<S: Reports + Display>(call: Arc<Call>, parent: Option<&'p Node<'p>>, scope: &S) -> Self {
        let level = scope.level();
        // A level no subscriber keeps has no span, and its site is not looked up.
        let kept = tracing_level(level) <= tracing::level_filters::LevelFilter::current();
        let site = kept
            .then(|| Site::span(call.target, scope.name(), level, &call.dispatch))
            .filter(|site| site.enabled(&call.dispatch));
        let span = match site {
            Some(site) => {
                let meta = site.metadata();
                let fields = meta.fields();
                let text = scope.to_string();
                let text: &str = &text;
                let text = &text as &dyn Value;
                let values = [(&fields.field("text").expect("declared"), Some(text))];
                let values = fields.value_set(&values);
                let parent = parent.and_then(Node::nearest);
                dispatcher::with_default(&call.dispatch, || match parent {
                    // In the nearest scope above it that is kept, whichever thread that is on.
                    Some(parent) => Span::child_of(parent, meta, &values),
                    // None is: in the span this thread is in, as the call's root is in its
                    // caller's.
                    None => Span::new(meta, &values),
                })
            }
            None => Span::none(),
        };
        // It draws if its span is kept at `Info` or above.
        let draws = level <= Level::Info && !span.is_disabled();
        let counts = match parent {
            Some(parent) => parent.counts_child(level, draws),
            None => draws,
        };
        Self {
            call,
            span,
            level,
            gauge: Gauge::default(),
            parent,
            counts,
            recorded: Mutex::new(None),
        }
    }

    // The span its reports go to: its own, or its nearest ancestor's with one.
    fn nearest(&self) -> Option<tracing::Id> {
        self.span
            .id()
            .or_else(|| self.parent.and_then(Node::nearest))
    }
}

// Dropped with the call's subscriber as the default: a registry closes a span's parent through
// the default, which a worker thread may not have.
impl Drop for Node<'_> {
    fn drop(&mut self) {
        if self.span.is_disabled() {
            return;
        }
        let span = std::mem::replace(&mut self.span, Span::none());
        dispatcher::with_default(&self.call.dispatch, || drop(span));
    }
}

impl Gauged for Node<'_> {
    fn gauge(&self) -> &Gauge {
        &self.gauge
    }
    fn level(&self) -> Level {
        self.level
    }
    fn parent(&self) -> Option<&Self> {
        self.parent
    }
    // A layer stores each record on the span, so only a move its bar would draw is recorded.
    fn show(&self, now: Reading) {
        if self.level > Level::Info || self.span.is_disabled() {
            return;
        }
        let mut recorded = lock(&self.recorded);
        let stand = match now {
            Reading::Nothing => return,
            Reading::Count(Progress { done, total }) => Stand::Count(coarse(done, total), total),
            Reading::Converging(Convergence { estimate, tol }) if estimate.is_finite() => {
                let first = match *recorded {
                    Some(Stand::Converging { first, .. }) => first,
                    _ => estimate,
                };
                let step = (super::share(first, estimate, tol) * super::STEPS as f64) as u64;
                Stand::Converging { first, step }
            }
            Reading::Converging(_) => return,
        };
        if *recorded == Some(stand) {
            return;
        }
        *recorded = Some(stand);
        let fields = self
            .span
            .metadata()
            .expect("an enabled span has metadata")
            .fields();
        let field = |name| fields.field(name).expect("declared");
        match now {
            Reading::Count(Progress { done, total }) => {
                let (done_field, total_field) = (field("done"), field("total"));
                let values = [
                    (&done_field, Some(&done as &dyn Value)),
                    (&total_field, total.as_ref().map(|t| t as &dyn Value)),
                ];
                self.span.record_all(&fields.value_set(&values));
            }
            Reading::Converging(Convergence { estimate, tol }) => {
                let (estimate_field, tol_field) = (field("estimate"), field("tol"));
                let values = [
                    (&estimate_field, Some(&estimate as &dyn Value)),
                    (&tol_field, Some(&tol as &dyn Value)),
                ];
                self.span.record_all(&fields.value_set(&values));
            }
            Reading::Nothing => {}
        }
    }
    fn counts(&self) -> bool {
        self.counts
    }
}

// A count as coarse as its bar: its share in steps of a known total, else about 1% of itself.
fn coarse(done: u64, total: Option<u64>) -> u64 {
    match total {
        Some(total) if total > 0 => {
            let steps = u128::from(done) * u128::from(super::STEPS) / u128::from(total);
            u64::try_from(steps).unwrap_or(u64::MAX)
        }
        _ => {
            let bits = u64::BITS - done.leading_zeros();
            match bits.checked_sub(7) {
                Some(shift) => (u64::from(bits) << 7) | (done >> shift),
                None => done,
            }
        }
    }
}

impl<S> Listen<S> for Node<'_>
where
    S: Reports + Display,
    S::Event: Display,
{
    fn open(&self, scope: &S) -> Opened<'_, S> {
        Opened::With(Box::new(Node::new(
            Arc::clone(&self.call),
            Some(self),
            scope,
        )))
    }
    fn progress(&self, progress: Progress) {
        Gauged::own(self, progress);
    }
    fn converge(&self, convergence: Convergence) {
        Gauged::converge(self, convergence);
    }
    fn hears(&self, level: Level) -> bool {
        self.call.events[level as usize].enabled(&self.call.dispatch)
    }
    fn event(&self, level: Level, event: &S::Event) {
        let site = self.call.events[level as usize];
        if !site.enabled(&self.call.dispatch) {
            return;
        }
        let meta = site.metadata();
        let fields = meta.fields();
        let message = format_args!("{event}");
        let values = [(
            &fields.field("message").expect("declared"),
            Some(&message as &dyn Value),
        )];
        let values = fields.value_set(&values);
        dispatcher::with_default(&self.call.dispatch, || match self.nearest() {
            Some(scope) => Event::child_of(scope, meta, &values),
            None => Event::dispatch(meta, &values),
        });
    }
    fn closed(&self, closed: Closed) {
        Gauged::ended(self, closed.ended);
        self.span.record("ended", super::how(closed.ended));
    }
}

// A callsite made at run time, one per target, name, level and kind, so a span carries its scope's
// name and a filter its library's target; made once and kept for the process.
struct Site {
    meta: OnceLock<Metadata<'static>>,
    // 0 never, 1 sometimes, 2 always, as the subscribers' interest says.
    interest: AtomicU8,
}

type Key = (&'static str, &'static str, Level, bool);

impl Site {
    // A scope's site; one made now registers with `dispatch` as the default, as on the thread that
    // called.
    fn span(
        target: &'static str,
        name: &'static str,
        level: Level,
        dispatch: &Dispatch,
    ) -> &'static Self {
        Self::get((target, name, level, true), dispatch)
    }

    // The event sites of `target`, one per level.
    fn events(target: &'static str, dispatch: &Dispatch) -> [&'static Self; 4] {
        [Level::Warn, Level::Info, Level::Debug, Level::Trace]
            .map(|level| Self::get((target, EVENT, level, false), dispatch))
    }

    fn get(key: Key, dispatch: &Dispatch) -> &'static Self {
        static SITES: OnceLock<Mutex<HashMap<Key, &'static Site>>> = OnceLock::new();
        let mut sites = lock(SITES.get_or_init(Mutex::default));
        if let Some(site) = sites.get(&key) {
            return site;
        }
        let (target, name, level, span) = key;
        let site: &'static Site = Box::leak(Box::new(Site {
            meta: OnceLock::new(),
            interest: AtomicU8::new(1),
        }));
        let (fields, kind) = match span {
            true => (SPAN_FIELDS, Kind::SPAN),
            false => (EVENT_FIELDS, Kind::EVENT),
        };
        let meta = Metadata::new(
            name,
            target,
            tracing_level(level),
            None,
            None,
            None,
            FieldSet::new(fields, Identifier(site)),
            kind,
        );
        let _ = site.meta.set(meta);
        // Outside `get_default`, where a site registered hears no subscriber.
        dispatcher::with_default(dispatch, || callsite::register(site));
        sites.insert(key, site);
        site
    }

    fn metadata(&'static self) -> &'static Metadata<'static> {
        self.meta.get().expect("set before registering")
    }

    // As tracing's own macros decide: the cached interest, then the subscriber where it varies.
    fn enabled(&'static self, dispatch: &Dispatch) -> bool {
        // Interest is shared by every subscriber in the process; a thread with none hears nothing.
        if dispatch.is::<NoSubscriber>() {
            return false;
        }
        let meta = self.metadata();
        if *meta.level() > tracing::level_filters::LevelFilter::current() {
            return false;
        }
        match self.interest.load(Ordering::Relaxed) {
            0 => false,
            2 => true,
            _ => dispatch.enabled(meta),
        }
    }
}

impl Callsite for Site {
    fn set_interest(&self, interest: Interest) {
        let value = match () {
            () if interest.is_never() => 0,
            () if interest.is_always() => 2,
            () => 1,
        };
        self.interest.store(value, Ordering::Relaxed);
    }
    fn metadata(&self) -> &Metadata<'_> {
        self.meta.get().expect("set before registering")
    }
}

/// `tracing`'s level for `level`.
pub(super) const fn tracing_level(level: Level) -> tracing::Level {
    match level {
        Level::Warn => tracing::Level::WARN,
        Level::Info => tracing::Level::INFO,
        Level::Debug => tracing::Level::DEBUG,
        Level::Trace => tracing::Level::TRACE,
    }
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::sync::atomic::{AtomicU64, Ordering};

    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    use super::{coarse, Spans};
    use crate::log::STEPS;
    use crate::{run, ControlRef, Interruption, Level, Listen, Opened, Reports};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Step {
        Call,
        Part,
    }

    impl fmt::Display for Step {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.name())
        }
    }

    impl Reports for Step {
        type Event = String;
        fn name(&self) -> &'static str {
            match self {
                Self::Call => "call",
                Self::Part => "part",
            }
        }
        fn level(&self) -> Level {
            match self {
                Self::Call => Level::Info,
                Self::Part => Level::Debug,
            }
        }
    }

    #[test]
    fn without_a_subscriber_a_call_opens_nothing() {
        let spans = Spans::new("unheard");
        let opened = Listen::<Step>::open(&spans, &Step::Call);
        assert!(matches!(opened, Opened::Skip));
    }

    // A subscriber that times scopes: it keeps every span and no event.
    struct ScopesOnly;

    static OPENED: AtomicU64 = AtomicU64::new(0);

    impl Subscriber for ScopesOnly {
        fn enabled(&self, meta: &Metadata<'_>) -> bool {
            meta.is_span()
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(OPENED.fetch_add(1, Ordering::Relaxed) + 1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, _: &Event<'_>) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    #[test]
    fn a_subscriber_that_keeps_spans_and_no_events_hears_the_call_s_scopes() {
        tracing::subscriber::with_default(ScopesOnly, || {
            let spans = Spans::new("inflight-scopes-only");
            let _ = run(ControlRef::listening(&spans), Step::Call, |call| {
                call.info(|| "unheard".to_string());
                call.within(Step::Part, |_| Ok::<(), Interruption>(()))
            });
        });
        assert_eq!(OPENED.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_count_of_a_huge_total_still_moves_in_steps() {
        assert_eq!(coarse(u64::MAX, Some(u64::MAX)), STEPS);
        assert_eq!(coarse(u64::MAX / 2, Some(u64::MAX)), STEPS / 2 - 1);
    }
}
