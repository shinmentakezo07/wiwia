//! Test-only tracing capture — the Rust twin of
//! `structlog.testing.capture_logs` that backs the round-238 wire-codec
//! drop-logging tests (AUDIT #807).
//!
//! `capture_events` runs a closure under a thread-local subscriber whose
//! only layer records every event it fires (level, target, event name,
//! fields) into a Vec. Thread-local (`set_default`) rather than global, so
//! cargo's parallel test threads cannot steal each other's events, and a
//! test that fires nothing simply gets an empty Vec.
//!
//! Field rendering matches how the codecs spell them: a bare string field
//! (`block_type = ctype`) keeps its verbatim value; a Debug-sigil field
//! (`block_type = ?c.get("type")`) is captured as its Debug rendering, so
//! assertions use `contains` for those.

use std::sync::{Arc, Mutex};

use tracing_subscriber::layer::SubscriberExt as _;

/// One captured `tracing` event.
#[derive(Debug, Clone)]
pub struct CapturedEvent {
    /// DEBUG/WARN/... — the codecs' drop traces are all debug.
    pub level: tracing::Level,
    /// The module that fired the event (tracing's per-event target) — the
    /// twin of structlog's named logger.
    pub target: String,
    /// The event name: the codecs pass it as the tracing message.
    pub message: String,
    /// The named fields, in declaration order, rendered as strings.
    pub fields: Vec<(String, String)>,
}

impl CapturedEvent {
    /// The recorded rendering of a named field, if the event carried it.
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
struct FieldVisitor {
    message: String,
    fields: Vec<(String, String)>,
}

impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }
}

struct CaptureLayer {
    events: Arc<Mutex<Vec<CapturedEvent>>>,
}

impl<S> tracing_subscriber::Layer<S> for CaptureLayer
where
    S: tracing::Subscriber,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = FieldVisitor::default();
        event.record(&mut visitor);
        self.events.lock().unwrap().push(CapturedEvent {
            level: *event.metadata().level(),
            target: event.metadata().target().to_string(),
            message: visitor.message,
            fields: visitor.fields,
        });
    }
}

/// Run `f` under a capturing subscriber and return every event it fired
/// plus `f`'s own result.
pub fn capture_events<R>(f: impl FnOnce() -> R) -> (Vec<CapturedEvent>, R) {
    let events: Arc<Mutex<Vec<CapturedEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(CaptureLayer {
        events: events.clone(),
    });
    let _guard = tracing::subscriber::set_default(subscriber);
    let out = f();
    drop(_guard);
    let mut guard = events.lock().unwrap();
    (std::mem::take(&mut *guard), out)
}
