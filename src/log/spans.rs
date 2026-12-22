//! A call's scopes and events as `tracing` spans and events, under the library's target, so a
//! subscriber's filter (`RUST_LOG=within=debug`) turns the log on.
//!
//! Each scope is a span named by its [`Reports::name`], at its level, with its wording in the
//! `text` field and its end in `ended`; each event is an event inside its scope's span, its wording
//! the message. A scope the filter drops has no span, and what it reports goes to its nearest
//! ancestor's.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tracing::callsite::{self, Callsite, Identifier};
use tracing::field::{FieldSet, Value};
use tracing::metadata::Kind;
use tracing::subscriber::{Interest, NoSubscriber};
use tracing::{dispatcher, Dispatch, Event, Metadata, Span};

use crate::observe::{lock, Closed, Level, Listen, Opened, Reports};

// A span's fields, in this order.
const SPAN_FIELDS: &[&str] = &["text", "ended"];
const EVENT_FIELDS: &[&str] = &["message"];
// The name of every event site; `tracing`'s own macros name theirs after the file and line.
const EVENT: &str = "event";

/// A call's log as `tracing` spans and events under `target`, a listener: pass it to a plain entry
/// point's call. Where no subscriber hears the calling thread, a call opens nothing.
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
        if !kept(tracing::Level::ERROR) {
            return Opened::Skip;
        }
        // The subscriber where the call starts hears it whole, its worker threads included.
        let dispatch = dispatcher::get_default(Dispatch::clone);
        // Before any site is made: one that registers where no subscriber hears it stays off for
        // the subscribers of other threads.
        if dispatch.is::<NoSubscriber>() {
            return Opened::Skip;
        }
        let call = Call {
            target: self.target,
            events: Site::events(self.target, &dispatch),
            caller: Span::current(),
            dispatch,
        };
        let caller = call.caller.id();
        Opened::With(Box::new(Node::new(Arc::new(call), caller, root)))
    }
}

// What a call's scopes share.
struct Call {
    target: &'static str,
    // The event sites, one per level, looked up once.
    events: [&'static Site; 4],
    // The span the call was made in, which no other thread is in; kept open for the call.
    caller: Span,
    dispatch: Dispatch,
}

// A scope as `Spans` hears it.
struct Node {
    call: Arc<Call>,
    // Its own span; disabled where the filter drops the scope.
    span: Span,
    // The span it sits in: its nearest ancestor's with one, or the caller's.
    above: Option<tracing::Id>,
}

impl Node {
    fn new<S: Reports + Display>(call: Arc<Call>, above: Option<tracing::Id>, scope: &S) -> Self {
        let level = scope.level();
        // A level no subscriber keeps has no span, and its site is not looked up.
        let site = kept(tracing_level(level))
            .then(|| Site::get((call.target, scope.name(), level, true), &call.dispatch))
            .filter(|site| site.enabled(&call.dispatch));
        let span = match site {
            Some(site) => {
                let meta = site.metadata();
                let fields = meta.fields();
                let text = scope.to_string();
                let text = &text as &dyn Value;
                let values = [(&fields.field("text").expect("declared"), Some(text))];
                let values = fields.value_set(&values);
                dispatcher::with_default(&call.dispatch, || {
                    Span::child_of(above.clone(), meta, &values)
                })
            }
            None => Span::none(),
        };
        Self { call, span, above }
    }

    // The span its reports and the scopes inside it go to: its own, or the one it sits in.
    fn nearest(&self) -> Option<tracing::Id> {
        self.span.id().or_else(|| self.above.clone())
    }
}

// Dropped with the call's subscriber as the default: a registry closes a span's parent through
// the default, which a worker thread may not have.
impl Drop for Node {
    fn drop(&mut self) {
        if !self.span.is_disabled() {
            dispatcher::with_default(&self.call.dispatch, || self.span = Span::none());
        }
    }
}

impl<S> Listen<S> for Node
where
    S: Reports + Display,
    S::Event: Display,
{
    fn open(&self, scope: &S) -> Opened<'_, S> {
        Opened::With(Box::new(Node::new(
            Arc::clone(&self.call),
            self.nearest(),
            scope,
        )))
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
        let message = tracing::field::display(event);
        let values = [(
            &fields.field("message").expect("declared"),
            Some(&message as &dyn Value),
        )];
        let values = fields.value_set(&values);
        dispatcher::with_default(&self.call.dispatch, || {
            Event::child_of(self.nearest(), meta, &values);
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
        sites.insert(key, site);
        // Registering calls the subscriber: not under the lock. Until it is done the subscriber is
        // asked each time.
        drop(sites);
        // Outside `get_default`, where a site registered hears no subscriber.
        dispatcher::with_default(dispatch, || callsite::register(site));
        site
    }

    // As tracing's own macros decide: the cached interest, then the subscriber where it varies.
    fn enabled(&'static self, dispatch: &Dispatch) -> bool {
        let meta = self.metadata();
        if !kept(*meta.level()) {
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

// Whether the build and any subscriber keep `level`: two loads.
fn kept(level: tracing::Level) -> bool {
    use tracing::level_filters::{LevelFilter, STATIC_MAX_LEVEL};
    level <= STATIC_MAX_LEVEL && level <= LevelFilter::current()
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

    use super::Spans;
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

    // As a subscriber that times one step, which a worker thread runs.
    #[test]
    fn a_kept_scope_of_a_dropped_root_sits_in_the_caller_s_span_on_any_thread() {
        let kept = filter_fn(|meta| meta.is_span() && meta.name() != "call");
        let one = heard_by(kept, || {
            let _in = tracing::info_span!("request").entered();
            let spans = Spans::new("inflight-spans-part");
            let _ = run(Control::listening(&spans), Step::Call, |call| {
                let part = || call.within(Step::Part, |_| Ok::<_, Interruption>(()));
                std::thread::scope(|threads| threads.spawn(part).join().unwrap())
            });
        });
        assert_eq!(one.spans, [("request", None), ("part", Some("request"))]);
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
}
