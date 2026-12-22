//! Tracing: rumble reports its work as [`tracing`] spans (targets under
//! `rumble`), so it shows up in whatever subscriber you run, and in
//! OpenTelemetry through `tracing-opentelemetry`. Operation spans become
//! children of the span current when the request arrives (e.g. your HTTP
//! server's request span). Names and attributes follow OpenTelemetry's
//! conventions and are the same for every transport:
//!
//! - `graphql.execute`, `graphql.subscribe` (a whole subscription) and
//!   `graphql.subscribe.event` (one result of it), with
//!   `graphql.operation.name`, `graphql.operation.type`, `rumble.transport`
//!   and optionally `graphql.document` and `graphql.variables` (JSON). A
//!   query subscription sharing its runs with equal ones reports its first event
//!   under its own span and later runs under the group's `graphql.subscribe`
//!   span (`rumble.transport` `shared`);
//! - `rumble.abilities.prepare`, resolving the caller's abilities on a table
//!   for an action (`rumble.table`, `rumble.action`, `rumble.abilities.*`);
//! - `rumble.filters.apply`, running application level filters
//!   (`rumble.filters.total`, `rumble.filters.allowed`);
//! - `rumble.plan.fallback`, a read the single-query planner can't express
//!   (`rumble.plan.reason`);
//! - `db.query`, one SQL statement (`db.system.name`, `db.operation.name`,
//!   `db.query.text`), inside Toasty's own `query` spans;
//! - `rumble.pubsub.publish` and `rumble.pubsub.receive`, changes shared with
//!   other instances; `rumble.webhook.deliver`, one webhook call;
//!   `rumble.change_feed.read`, one read of the change feed;
//!   MCP requests (`mcp.method.name`, `gen_ai.tool.name`).
//!
//! Failed spans carry `otel.status_code` `ERROR` and `otel.status_message`
//! (the unmasked message). Internal errors are also logged as `error` events,
//! and query subscriptions log why they run again as `debug` events. Root spans
//! carry `rumble.instance`, the id other instances know this one by.

use std::sync::Arc;

use serde_json::Value as Json;

/// What operation spans carry.
#[derive(Clone)]
pub struct TelemetryConfig {
    /// Attaches the operation source as `graphql.document`. It may hold
    /// inline argument values, i.e. user data. Default on.
    pub include_document: bool,

    /// Attaches the variables as `graphql.variables` (JSON); `redact` may
    /// change or drop them first. Default on.
    pub include_variables: bool,

    pub redact: Option<Arc<dyn Fn(Json) -> Option<Json> + Send + Sync>>,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self { include_document: true, include_variables: true, redact: None }
    }
}

impl TelemetryConfig {
    /// Changes or drops the variables before they are attached.
    pub fn redact(mut self, f: impl Fn(Json) -> Option<Json> + Send + Sync + 'static) -> Self {
        self.redact = Some(Arc::new(f));
        self
    }
}

/// An info span with the OpenTelemetry status fields, which [`fail`] fills.
macro_rules! span {
    (parent: $parent:expr, $name:literal $(, $($fields:tt)*)?) => {
        tracing::info_span!(
            parent: $parent,
            $name,
            otel.status_code = tracing::field::Empty,
            otel.status_message = tracing::field::Empty
            $(, $($fields)*)?
        )
    };
    ($name:literal $(, $($fields:tt)*)?) => {
        tracing::info_span!(
            $name,
            otel.status_code = tracing::field::Empty,
            otel.status_message = tracing::field::Empty
            $(, $($fields)*)?
        )
    };
}

pub(crate) use span;

/// Marks a span failed, the way OpenTelemetry reads it.
pub(crate) fn fail(span: &tracing::Span, message: &str) {
    span.record("otel.status_code", "ERROR");
    span.record("otel.status_message", message);
}

/// The span of a whole operation, `graphql.subscribe` for a subscription
/// streamed, `graphql.execute` otherwise. A child of the current span; with
/// `root` a trace of its own that follows from it.
pub(crate) fn operation_span(
    config: &TelemetryConfig,
    request: &async_graphql::Request,
    transport: &str,
    instance: &str,
    subscribe: bool,
    root: bool,
) -> tracing::Span {
    use tracing::field::Empty;

    macro_rules! op {
        ($name:literal) => {
            tracing::info_span!(
                parent: if root { None } else { tracing::Span::current().id() },
                $name,
                otel.status_code = Empty,
                otel.status_message = Empty,
                rumble.transport = transport,
                rumble.instance = instance,
                graphql.operation.name = Empty,
                graphql.operation.type = Empty,
                graphql.document = Empty,
                graphql.variables = Empty
            )
        };
    }

    let span = if subscribe { op!("graphql.subscribe") } else { op!("graphql.execute") };
    if root {
        span.follows_from(tracing::Span::current());
    }

    if !span.is_disabled() {
        record_operation(&span, config, request);
    }

    span
}

fn record_operation(span: &tracing::Span, config: &TelemetryConfig, request: &async_graphql::Request) {
    let doc = async_graphql::parser::parse_query(&request.query).ok();
    let op = doc.as_ref().and_then(|d| {
        d.operations.iter().find(|(name, _)| match (&request.operation_name, name) {
            (Some(want), Some(n)) => want == n.as_str(),
            _ => true,
        })
    });

    if let Some((name, op)) = op {
        if let Some(n) = name.map(|n| n.to_string()).or_else(|| request.operation_name.clone()) {
            span.record("graphql.operation.name", n);
        }

        let ty = match op.node.ty {
            async_graphql::parser::types::OperationType::Query => "query",
            async_graphql::parser::types::OperationType::Mutation => "mutation",
            async_graphql::parser::types::OperationType::Subscription => "subscription",
        };

        span.record("graphql.operation.type", ty);
    }

    if config.include_document {
        span.record("graphql.document", request.query.as_str());
    }

    if config.include_variables {
        let vars = serde_json::to_value(&request.variables).unwrap_or(Json::Null);
        let vars = match &config.redact {
            Some(redact) => redact(vars),
            None => Some(vars),
        };

        if let Some(vars @ Json::Object(_)) = vars {
            span.record("graphql.variables", vars.to_string());
        }
    }
}

/// Polls a stream inside `span`, so work done while it yields reports
/// under it.
pub(crate) fn in_span<S>(span: tracing::Span, stream: S) -> futures_util::stream::BoxStream<'static, S::Item>
where
    S: futures_util::Stream + Send + Unpin + 'static,
    S::Item: Send,
{
    use futures_util::StreamExt;
    use tracing::Instrument;

    futures_util::stream::unfold(stream, move |mut stream| {
        async move { stream.next().await.map(|item| (item, stream)) }.instrument(span.clone())
    })
    .boxed()
}
