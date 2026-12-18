//! Test-only: records what is logged as structured lines (level, target,
//! message, fields, and the spans it was logged in), so that a test can assert
//! on a field rather than on how the `fmt` layer happens to print it.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex, Once};

use tracing::field::{Field, Visit};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber, span};
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{EnvFilter, Layer};

/// One logged line.
#[derive(Debug, Clone)]
pub(crate) struct Line {
    pub level: Level,
    pub target: String,
    pub message: String,
    pub fields: BTreeMap<String, String>,
    /// The spans it is in, outermost first: name and fields.
    pub spans: Vec<(String, BTreeMap<String, String>)>,
}

impl Line {
    pub(crate) fn field(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }
}

/// The lines logged so far.
#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<Line>>>);

impl Captured {
    pub(crate) fn lines(&self) -> Vec<Line> {
        self.0.lock().unwrap().clone()
    }

    /// The lines whose message is `message`.
    pub(crate) fn with_message(&self, message: &str) -> Vec<Line> {
        self.lines()
            .into_iter()
            .filter(|l| l.message == message)
            .collect()
    }

    /// The one line whose message is `message`.
    pub(crate) fn one(&self, message: &str) -> Line {
        let found = self.with_message(message);
        assert_eq!(
            found.len(),
            1,
            "expected one {message:?} line, got: {:#?}",
            self.lines()
        );
        found.into_iter().next().unwrap()
    }
}

/// The process-wide default subscriber of the test binary: it logs nothing,
/// and tells `tracing` that every callsite is wanted *sometimes*, so that
/// whether a line is logged is asked of the current thread's subscriber each
/// time.
///
/// Without it, a test that captures with `set_default` (thread-local) can lose
/// lines: `tracing` caches per process whether a callsite is wanted, decided
/// when it is first reached, and while one subscriber is registered
/// tracing-core 0.1 asks only the default subscriber of the thread that
/// reached it first (`Rebuilder::JustOne`). Another test, with no subscriber,
/// reaching a span or event first would cache it as never wanted. With this
/// as every thread's fallback, no thread can answer "never".
/// `TESTING_LESSONS.md` lesson 20.
struct InterestGuard;

impl Subscriber for InterestGuard {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        false
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        // Never called: `enabled` is false for every span.
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

/// Installs [`InterestGuard`] as the global default, once per process. Call it
/// before every thread-local subscriber a test sets ([`capture`] does).
///
/// The rebuild afterwards covers a callsite another thread registered while
/// the guard was registered but not yet the global default, which would
/// otherwise keep the "never" it was given then.
pub(crate) fn guard_interest() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::subscriber::set_global_default(InterestGuard)
            .expect("nothing else in the test binary sets a global subscriber");
        tracing::callsite::rebuild_interest_cache();
    });
}

/// Logs through `filter` into the returned [`Captured`] while the guard is
/// held, on this thread.
pub(crate) fn capture(filter: EnvFilter) -> (Captured, tracing::subscriber::DefaultGuard) {
    guard_interest();
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry()
        .with(filter)
        .with(captured.clone());
    (captured, tracing::subscriber::set_default(subscriber))
}

/// [`capture`] of everything, TRACE and above.
pub(crate) fn capture_all() -> (Captured, tracing::subscriber::DefaultGuard) {
    capture(EnvFilter::new("trace"))
}

/// Records, for each line logged on this thread while the guard is held,
/// whether `lock` could be had for writing at that moment: `true` means the
/// line was logged with the lock released (ADR-080, issue #623).
pub(crate) fn capture_lock_state<T: Send + Sync + 'static>(
    lock: &Arc<tokio::sync::RwLock<T>>,
) -> (LockStates, tracing::subscriber::DefaultGuard) {
    guard_interest();
    let states = LockStates::default();
    let subscriber = tracing_subscriber::registry().with(LockProbe {
        lock: Arc::clone(lock),
        states: states.clone(),
    });
    (states, tracing::subscriber::set_default(subscriber))
}

/// What [`capture_lock_state`] records.
#[derive(Clone, Default)]
pub(crate) struct LockStates(Arc<Mutex<Vec<(String, bool)>>>);

impl LockStates {
    /// Asserts that lines whose message starts with `message` were logged, all
    /// of them with the lock released.
    pub(crate) fn assert_released(&self, message: &str) {
        let states = self.0.lock().unwrap();
        let of_message: Vec<_> = states
            .iter()
            .filter(|(m, _)| m.starts_with(message))
            .collect();
        assert!(!of_message.is_empty(), "no {message:?} line: {states:#?}");
        assert!(
            of_message.iter().all(|(_, released)| *released),
            "logged with the state lock held: {of_message:#?}"
        );
    }
}

struct LockProbe<T> {
    lock: Arc<tokio::sync::RwLock<T>>,
    states: LockStates,
}

impl<S: Subscriber, T: Send + Sync + 'static> Layer<S> for LockProbe<T> {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let message = fields.0.remove("message").unwrap_or_default();
        let released = self.lock.try_write().is_ok();
        self.states.0.lock().unwrap().push((message, released));
    }
}

struct SpanFields(BTreeMap<String, String>);

#[derive(Default)]
struct Fields(BTreeMap<String, String>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }
}

impl<S> Layer<S> for Captured
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(SpanFields(fields.0));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let message = fields.0.remove("message").unwrap_or_default();
        let spans = ctx
            .event_scope(event)
            .map(|scope| {
                scope
                    .from_root()
                    .map(|span| {
                        let fields = span
                            .extensions()
                            .get::<SpanFields>()
                            .map(|f| f.0.clone())
                            .unwrap_or_default();
                        (span.name().to_owned(), fields)
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.0.lock().unwrap().push(Line {
            level: *event.metadata().level(),
            target: event.metadata().target().to_owned(),
            message,
            fields: fields.0,
            spans,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One span and one line in it, at callsites only this test reaches.
    fn log_in_a_span() {
        let span = tracing::info_span!("forced", peer = "192.0.2.1");
        let _entered = span.enter();
        tracing::warn!("forced-ordering line");
    }

    /// The order that loses lines without [`InterestGuard`]: this thread
    /// captures, then another thread with no subscriber reaches the span and
    /// the event first. With only a thread-local subscriber, tracing-core
    /// would cache both as never wanted, from that thread's default.
    #[test]
    fn a_callsite_another_thread_reached_first_is_still_captured() {
        let (captured, _guard) = capture_all();
        std::thread::spawn(log_in_a_span).join().unwrap();
        log_in_a_span();
        let line = captured.one("forced-ordering line");
        assert_eq!(line.spans.len(), 1, "{line:?}");
        assert_eq!(line.spans[0].0, "forced");
        assert_eq!(
            line.spans[0].1.get("peer").map(String::as_str),
            Some("192.0.2.1")
        );
    }
}
