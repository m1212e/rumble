//! Tracing: rumble reports what it does as spans to a [`Telemetry`] the host
//! supplies (OpenTelemetry in the TS package, the `tracing` crate in Rust,
//! see [`TracingTelemetry`]). Span and attribute names follow OpenTelemetry's
//! GraphQL conventions and are the same for every transport:
//!
//! - `graphql.execute`, `graphql.subscribe` (a whole subscription) and
//!   `graphql.subscribe.event` (one result of it), with
//!   `graphql.operation.name`, `graphql.operation.type`, `rumble.transport`
//!   and optionally `graphql.document` and `graphql.variables.<name>`. A
//!   live query sharing its runs with equal ones reports its first event
//!   under its own span and later runs under the group's `graphql.subscribe`
//!   span (`rumble.transport` `live`);
//! - `rumble.abilities.prepare`, resolving the caller's abilities on a table
//!   for an action (`rumble.table`, `rumble.action`, `rumble.abilities.*`);
//! - `rumble.filters.apply`, running application level filters
//!   (`rumble.filters.total`, `rumble.filters.allowed`).

use std::sync::Arc;

use serde_json::Value as Json;

/// An attribute value.
#[derive(Debug, Clone, PartialEq)]
pub enum Attr {
    Str(String),
    Int(i64),
    Bool(bool),
}

impl From<&str> for Attr {
    fn from(v: &str) -> Self {
        Attr::Str(v.into())
    }
}
impl From<String> for Attr {
    fn from(v: String) -> Self {
        Attr::Str(v)
    }
}
impl From<i64> for Attr {
    fn from(v: i64) -> Self {
        Attr::Int(v)
    }
}
impl From<usize> for Attr {
    fn from(v: usize) -> Self {
        Attr::Int(v as i64)
    }
}
impl From<bool> for Attr {
    fn from(v: bool) -> Self {
        Attr::Bool(v)
    }
}

pub type Attrs = Vec<(String, Attr)>;

/// Receives rumble's spans. Ids are the host's: `start` returns one and the
/// others refer to it.
pub trait Telemetry: Send + Sync {
    fn start(&self, parent: Option<u64>, name: &'static str, attrs: Attrs) -> u64;
    fn set(&self, span: u64, attrs: Attrs);
    /// Ends the span; `error` marks it failed.
    fn end(&self, span: u64, error: Option<&str>);
    /// The trace a running span belongs to, so reported errors can name it.
    fn trace_id(&self, _span: u64) -> Option<String> {
        None
    }
}

/// What operation spans carry.
#[derive(Clone)]
pub struct TelemetryConfig {
    pub telemetry: Arc<dyn Telemetry>,
    /// Attaches the operation source as `graphql.document`. It may hold
    /// inline argument values, i.e. user data.
    pub include_document: bool,
    /// Attaches variables as `graphql.variables.<name>`; `redact` may change
    /// or drop them first.
    pub include_variables: bool,
    pub redact: Option<Arc<dyn Fn(Json) -> Option<Json> + Send + Sync>>,
}

impl TelemetryConfig {
    pub fn new(telemetry: Arc<dyn Telemetry>) -> Self {
        Self { telemetry, include_document: true, include_variables: true, redact: None }
    }
}

/// A started span; ends when dropped.
pub(crate) struct Span {
    telemetry: Option<Arc<dyn Telemetry>>,
    id: u64,
    error: Option<String>,
}

impl Span {
    pub fn none() -> Self {
        Self { telemetry: None, id: 0, error: None }
    }

    pub fn start(telemetry: Option<&Arc<dyn Telemetry>>, parent: Option<u64>, name: &'static str, attrs: Attrs) -> Self {
        match telemetry {
            Some(t) => Self { id: t.start(parent, name, attrs), telemetry: Some(t.clone()), error: None },
            None => Self::none(),
        }
    }

    pub fn id(&self) -> Option<u64> {
        self.telemetry.as_ref().map(|_| self.id)
    }

    pub fn set(&self, attrs: Attrs) {
        if let Some(t) = &self.telemetry {
            t.set(self.id, attrs);
        }
    }

    pub fn fail(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some(t) = &self.telemetry {
            t.end(self.id, self.error.as_deref());
        }
    }
}

pub(crate) fn attrs<const N: usize>(list: [(&str, Attr); N]) -> Attrs {
    list.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// The attributes of an operation span.
pub(crate) fn operation_attrs(config: &TelemetryConfig, request: &async_graphql::Request, transport: &str) -> Attrs {
    let mut out = attrs([("rumble.transport", transport.into())]);
    let doc = async_graphql::parser::parse_query(&request.query).ok();
    let op = doc.as_ref().and_then(|d| {
        d.operations.iter().find(|(name, _)| match (&request.operation_name, name) {
            (Some(want), Some(n)) => want == n.as_str(),
            _ => true,
        })
    });
    if let Some((name, op)) = op {
        if let Some(n) = name.map(|n| n.to_string()).or_else(|| request.operation_name.clone()) {
            out.push(("graphql.operation.name".into(), n.into()));
        }
        let ty = match op.node.ty {
            async_graphql::parser::types::OperationType::Query => "query",
            async_graphql::parser::types::OperationType::Mutation => "mutation",
            async_graphql::parser::types::OperationType::Subscription => "subscription",
        };
        out.push(("graphql.operation.type".into(), ty.into()));
    }
    if config.include_document {
        out.push(("graphql.document".into(), request.query.clone().into()));
    }
    if config.include_variables {
        let vars = serde_json::to_value(&request.variables).unwrap_or(Json::Null);
        let vars = match &config.redact {
            Some(redact) => redact(vars),
            None => Some(vars),
        };
        if let Some(Json::Object(vars)) = vars {
            for (k, v) in vars {
                let v = match v {
                    Json::String(s) => Attr::Str(s),
                    Json::Bool(b) => Attr::Bool(b),
                    Json::Number(n) if n.is_i64() => Attr::Int(n.as_i64().unwrap()),
                    other => Attr::Str(other.to_string()),
                };
                out.push((format!("graphql.variables.{k}"), v));
            }
        }
    }
    out
}

/// Reports spans to OpenTelemetry. Operation spans without a parent of
/// rumble's become children of the current context (e.g. the request span of
/// your HTTP server).
#[cfg(feature = "opentelemetry")]
pub struct OtelTelemetry {
    tracer: opentelemetry::global::BoxedTracer,
    spans: std::sync::Mutex<std::collections::HashMap<u64, opentelemetry::Context>>,
    next: std::sync::atomic::AtomicU64,
}

#[cfg(feature = "opentelemetry")]
impl OtelTelemetry {
    /// Uses the global tracer provider.
    pub fn global() -> Self {
        Self::new(opentelemetry::global::tracer("rumble"))
    }

    pub fn new(tracer: opentelemetry::global::BoxedTracer) -> Self {
        Self { tracer, spans: Default::default(), next: std::sync::atomic::AtomicU64::new(1) }
    }
}

#[cfg(feature = "opentelemetry")]
fn key_values(attrs: Attrs) -> Vec<opentelemetry::KeyValue> {
    attrs
        .into_iter()
        .map(|(k, v)| match v {
            Attr::Str(s) => opentelemetry::KeyValue::new(k, s),
            Attr::Int(i) => opentelemetry::KeyValue::new(k, i),
            Attr::Bool(b) => opentelemetry::KeyValue::new(k, b),
        })
        .collect()
}

#[cfg(feature = "opentelemetry")]
impl Telemetry for OtelTelemetry {
    fn start(&self, parent: Option<u64>, name: &'static str, attrs: Attrs) -> u64 {
        use opentelemetry::trace::{TraceContextExt, Tracer};
        let parent = parent
            .and_then(|p| self.spans.lock().unwrap().get(&p).cloned())
            .unwrap_or_else(opentelemetry::Context::current);
        let span = self
            .tracer
            .span_builder(name)
            .with_attributes(key_values(attrs))
            .start_with_context(&self.tracer, &parent);
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.spans.lock().unwrap().insert(id, parent.with_span(span));
        id
    }

    fn set(&self, span: u64, attrs: Attrs) {
        use opentelemetry::trace::TraceContextExt;
        if let Some(cx) = self.spans.lock().unwrap().get(&span) {
            cx.span().set_attributes(key_values(attrs));
        }
    }

    fn trace_id(&self, span: u64) -> Option<String> {
        use opentelemetry::trace::TraceContextExt;
        let spans = self.spans.lock().unwrap();
        Some(spans.get(&span)?.span().span_context().trace_id().to_string())
    }

    fn end(&self, span: u64, error: Option<&str>) {
        use opentelemetry::trace::{Status, TraceContextExt};
        if let Some(cx) = self.spans.lock().unwrap().remove(&span) {
            let span = cx.span();
            if let Some(e) = error {
                span.set_status(Status::error(e.to_string()));
            }
            span.end();
        }
    }
}
