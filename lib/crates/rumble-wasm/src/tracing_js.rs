//! Writes the engine's `tracing` spans to OpenTelemetry and to the logger of
//! the engine that made them. One global subscriber serves every engine of the
//! module: a span names its engine through `rumble.instance` (root spans) or
//! inherits it from its parent. A span starts on the JS side when it is
//! first entered (or gets a child, or ends), so it has the attributes recorded
//! right after creation, and its name (`otel.name`).
//!
//! The functions of the app that run here (tracer, logger, redactors) may call
//! rumble themselves, so no lock is held while they do.

mod layer;
mod options;
mod otel;
mod sink;
mod span;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Once, OnceLock};

use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

use self::layer::JsLayer;
use self::span::started;

pub use options::{LoggerOptions, OtelOptions};
pub use otel::OtelApi;
pub use sink::Sink;

fn sinks() -> &'static Mutex<HashMap<String, Arc<Sink>>> {
    static SINKS: OnceLock<Mutex<HashMap<String, Arc<Sink>>>> = OnceLock::new();
    SINKS.get_or_init(Default::default)
}

fn sink_of(instance: &str) -> Option<Arc<Sink>> {
    sinks().lock().unwrap().get(instance).cloned()
}

/// Sends the spans of the engine `instance` to `sink`.
pub fn register(instance: &str, sink: Arc<Sink>) {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let layer = JsLayer.with_filter(tracing_subscriber::filter::filter_fn(|m| {
            m.is_span() && m.target().starts_with("rumble") && *m.level() <= tracing::Level::INFO
        }));

        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer));
    });

    sinks().lock().unwrap().insert(instance.to_owned(), sink);
}

pub fn unregister(instance: &str) {
    sinks().lock().unwrap().remove(instance);
}

/// The OpenTelemetry trace of the span current now.
pub fn current_trace_id() -> Option<String> {
    let id = tracing::Span::current().id()?;

    tracing::dispatcher::get_default(|d| {
        let registry = d.downcast_ref::<tracing_subscriber::Registry>()?;
        let (sink, span) = started(&registry.span(&id)?)?;
        sink.trace_id(span.as_ref())
    })
}
