//! A call's scopes and events as `tracing` spans and events, under the library's target, so a
//! subscriber's filter (`RUST_LOG=within=debug`) turns the log on.
//!
//! Each scope is a span named by its [`Reports::name`], at its level, with its wording in the
//! `text` field; each event is an event inside its scope's span, its wording the message. A scope
//! the filter drops has no span, and what it reports goes to its nearest ancestor's. A kept scope
//! records its reading on its span each time it moves (`done` and `total`, or `estimate` and
//! `tol`), and its end in `ended`, for a layer to draw.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tracing::callsite::{self, Callsite, Identifier};
use tracing::field::{FieldSet, Value};
use tracing::metadata::Kind;
use tracing::subscriber::{Interest, NoSubscriber};
use tracing::{dispatcher, Dispatch, Event, Metadata, Span};

use crate::observe::{lock, Closed, Convergence, Level, Listen, Opened, Progress, Reports};

// A span's fields, in this order.
const SPAN_FIELDS: &[&str] = &["text", "done", "total", "estimate", "tol", "ended"];
const EVENT_FIELDS: &[&str] = &["message"];
// The name of every event site; `tracing`'s own macros name theirs after the file and line.
const EVENT: &str = "event";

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
    parent: Option<&'p Node<'p>>,
    // Where its count and its convergence last stood, as recorded: a reading moves the span only
    // when its stand moves.
    recorded: Mutex<Recorded>,
}

// Where a scope's count (its coarse share, and its total) and its convergence (the estimate's
// decimal exponent, in twentieths) last stood.
#[derive(Default)]
struct Recorded {
    count: Option<(u64, Option<u64>)>,
    converging: Option<i64>,
}

// The steps a count with a total is recorded in.
const STEPS: u64 = 1000;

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
        Self {
            call,
            span,
            parent,
            recorded: Mutex::default(),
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

impl Node<'_> {
    // A layer stores each record on the span, so a reading is recorded only once its stand moves.
    fn moved<T: PartialEq>(
        &self,
        stand: T,
        slot: impl FnOnce(&mut Recorded) -> &mut Option<T>,
    ) -> bool {
        if self.span.is_disabled() {
            return false;
        }
        let mut recorded = lock(&self.recorded);
        let slot = slot(&mut recorded);
        let moved = slot.as_ref() != Some(&stand);
        *slot = Some(stand);
        moved
    }

    fn record(&self, values: [(&str, Option<&dyn Value>); 2]) {
        let fields = self
            .span
            .metadata()
            .expect("an enabled span has metadata")
            .fields();
        let [(a, a_value), (b, b_value)] = values;
        let (a, b) = (
            fields.field(a).expect("declared"),
            fields.field(b).expect("declared"),
        );
        self.span
            .record_all(&fields.value_set(&[(&a, a_value), (&b, b_value)]));
    }
}

// A count, coarse: its share in steps of a known total, else about 1% of itself.
fn coarse(done: u64, total: Option<u64>) -> u64 {
    match total {
        Some(total) if total > 0 => {
            let steps = u128::from(done) * u128::from(STEPS) / u128::from(total);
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
    fn progress(&self, Progress { done, total }: Progress) {
        if self.moved((coarse(done, total), total), |r| &mut r.count) {
            let total = total.as_ref().map(|t| t as &dyn Value);
            self.record([("done", Some(&done)), ("total", total)]);
        }
    }
    fn converge(&self, Convergence { estimate, tol }: Convergence) {
        let stand = (estimate.log10() * 20.0).floor() as i64;
        if estimate.is_finite() && self.moved(stand, |r| &mut r.converging) {
            self.record([("estimate", Some(&estimate)), ("tol", Some(&tol))]);
        }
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
const fn tracing_level(level: Level) -> tracing::Level {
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
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::filter::{filter_fn, Targets};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::{LookupSpan, Registry};

    use super::{coarse, Spans, STEPS};
    use crate::observe::lock;
    use crate::{run, Control, Interruption, Level, Listen, Opened, Reports};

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

    // What a subscriber heard: each span's name and its parent's, each event's level, message and
    // span, and each record on a span, as `field=value` pairs.
    #[derive(Default)]
    struct Heard {
        spans: Vec<(&'static str, Option<&'static str>)>,
        events: Vec<(tracing::Level, String, Option<&'static str>)>,
        records: Vec<(&'static str, String)>,
    }

    struct Hears(Arc<Mutex<Heard>>);

    struct Pairs(Vec<String>);

    impl Visit for Pairs {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.0.push(format!("{}={value:?}", field.name()));
        }
    }

    impl<R: Subscriber + for<'a> LookupSpan<'a>> Layer<R> for Hears {
        fn on_new_span(&self, _: &Attributes<'_>, id: &Id, ctx: Context<'_, R>) {
            let span = ctx.span(id).expect("a new span");
            let parent = span.parent().map(|parent| parent.name());
            lock(&self.0).spans.push((span.name(), parent));
        }
        fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, R>) {
            let mut pairs = Pairs(Vec::new());
            values.record(&mut pairs);
            let name = ctx.span(id).expect("an open span").name();
            lock(&self.0).records.push((name, pairs.0.join(" ")));
        }
        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, R>) {
            let mut pairs = Pairs(Vec::new());
            event.record(&mut pairs);
            let message = pairs.0.join(" ").replacen("message=", "", 1);
            let span = ctx.event_span(event).map(|span| span.name());
            lock(&self.0)
                .events
                .push((*event.metadata().level(), message, span));
        }
    }

    // What a subscriber that keeps what `filter` does hears of `body`.
    fn heard_by(
        filter: impl Layer<Registry> + Send + Sync + 'static,
        body: impl FnOnce(),
    ) -> Heard {
        let seen = Arc::new(Mutex::new(Heard::default()));
        let subscriber = tracing_subscriber::registry()
            .with(filter)
            .with(Hears(Arc::clone(&seen)));
        tracing::subscriber::with_default(subscriber, body);
        let heard = std::mem::take(&mut *lock(&seen));
        heard
    }

    // What a subscriber that keeps `target` down to `level` hears of `body`.
    fn heard(target: &'static str, level: tracing::Level, body: impl FnOnce(&Spans)) -> Heard {
        let filter = Targets::new().with_target(target, level);
        heard_by(filter, || body(&Spans::new(target)))
    }

    // A call at `Info` with a part at `Debug` that warns.
    fn a_call_with_a_part_that_warns(spans: &Spans) {
        let _ = run(Control::listening(spans), Step::Call, |call| {
            call.info(|| "start".to_string());
            call.within(Step::Part, |part| {
                part.warn(|| "careful".to_string());
                part.debug(|| "fine".to_string());
                Ok::<(), Interruption>(())
            })
        });
    }

    #[test]
    fn a_subscriber_hears_the_scopes_and_events_its_filter_keeps() {
        let info = heard(
            "inflight-spans-info",
            tracing::Level::INFO,
            a_call_with_a_part_that_warns,
        );
        assert_eq!(info.spans, [("call", None)]);
        // The part has no span: its warning sits in the nearest scope that has one.
        assert_eq!(
            info.events,
            [
                (tracing::Level::INFO, "start".to_string(), Some("call")),
                (tracing::Level::WARN, "careful".to_string(), Some("call")),
            ]
        );
        assert_eq!(info.records, [("call", "ended=\"done\"".to_string())]);

        let warn = heard(
            "inflight-spans-warn",
            tracing::Level::WARN,
            a_call_with_a_part_that_warns,
        );
        // No span is kept, so the warning stands alone.
        assert_eq!(warn.spans, []);
        assert_eq!(
            warn.events,
            [(tracing::Level::WARN, "careful".to_string(), None)]
        );
    }

    // As a subscriber that times scopes.
    #[test]
    fn a_subscriber_that_keeps_spans_and_no_events_hears_the_call_s_scopes() {
        let scopes = heard_by(filter_fn(|meta| meta.is_span()), || {
            a_call_with_a_part_that_warns(&Spans::new("inflight-spans-only"));
        });
        assert_eq!(scopes.spans, [("call", None), ("part", Some("call"))]);
        assert!(scopes.events.is_empty());
    }

    #[test]
    fn a_call_s_root_span_sits_in_the_span_its_caller_is_in() {
        let heard = heard("inflight-spans-root", tracing::Level::DEBUG, |spans| {
            let request = tracing::info_span!(target: "inflight-spans-root", "request");
            let _in = request.enter();
            a_call_with_a_part_that_warns(spans);
        });
        assert_eq!(
            heard.spans,
            [
                ("request", None),
                ("call", Some("request")),
                ("part", Some("call"))
            ]
        );
    }

    #[test]
    fn a_count_is_recorded_on_its_scope_s_span_each_time_its_bar_would_move() {
        let heard = heard("inflight-spans-count", tracing::Level::INFO, |spans| {
            let _ = run(Control::listening(spans), Step::Call, |call| {
                let items = call.count(2, "items");
                items.advance(1);
                items.advance(1);
                Ok::<(), Interruption>(())
            });
        });
        assert_eq!(
            heard.records,
            [
                ("call", "done=0 total=2".to_string()),
                ("call", "done=1 total=2".to_string()),
                ("call", "done=2 total=2".to_string()),
                ("call", "ended=\"done\"".to_string()),
            ]
        );
    }

    #[test]
    fn a_count_of_a_huge_total_still_moves_in_steps() {
        assert_eq!(coarse(u64::MAX, Some(u64::MAX)), STEPS);
        assert_eq!(coarse(u64::MAX / 2, Some(u64::MAX)), STEPS / 2 - 1);
    }
}
