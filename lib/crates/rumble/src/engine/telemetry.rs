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

use async_graphql::parser::types::OperationType;
use serde_json::Value as Json;
use toasty_core::Schema;
use toasty_core::driver;

use crate::engine::session::Transport;
use crate::engine::shared::Shared;
use crate::engine::{Operation, sql_bridge};

/// What operation spans carry.
#[derive(Clone)]
pub struct TelemetryConfig {
    /// Attaches the operation source as `graphql.document`. Clients may write
    /// values into it instead of sending variables, i.e. user data. Default on.
    pub include_document: bool,

    /// Attaches the variables as `graphql.variables` (JSON), which may hold
    /// passwords and personal data; `redact` may change or drop them first.
    /// Default off, but the message of an error may quote a value that was
    /// refused.
    pub include_variables: bool,

    /// What changes or drops the variables before they are attached.
    pub redact: Option<Arc<dyn Fn(Json) -> Option<Json> + Send + Sync>>,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self { include_document: true, include_variables: false, redact: None }
    }
}

impl TelemetryConfig {
    /// Attaches the variables, changed or dropped by `f` before.
    pub fn redact(mut self, f: impl Fn(Json) -> Option<Json> + Send + Sync + 'static) -> Self {
        self.include_variables = true;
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

/// What the span of an operation belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Parent {
    /// A child of the current span.
    Current,

    /// A trace of its own that follows from the current span.
    Follows,
}

/// The span of a whole operation, `graphql.subscribe` for a subscription,
/// `graphql.execute` otherwise.
pub(crate) fn operation_span(
    shared: &Shared,
    transport: Transport,
    request: &async_graphql::Request,
    operation: Option<&Operation>,
    parent: Parent,
) -> tracing::Span {
    use tracing::field::Empty;

    macro_rules! op {
        ($name:literal) => {
            tracing::info_span!(
                parent: if parent == Parent::Follows { None } else { tracing::Span::current().id() },
                $name,
                otel.status_code = Empty,
                otel.status_message = Empty,
                rumble.transport = transport.name(),
                rumble.instance = shared.instance.as_str(),
                graphql.operation.name = Empty,
                graphql.operation.type = Empty,
                graphql.document = Empty,
                graphql.variables = Empty
            )
        };
    }

    let subscription = operation.is_some_and(|o| o.kind == OperationType::Subscription);
    let span = if subscription { op!("graphql.subscribe") } else { op!("graphql.execute") };
    if parent == Parent::Follows {
        span.follows_from(tracing::Span::current());
    }

    if !span.is_disabled() {
        record_operation(&span, &shared.telemetry, request, operation);
    }

    span
}

fn record_operation(
    span: &tracing::Span,
    config: &TelemetryConfig,
    request: &async_graphql::Request,
    operation: Option<&Operation>,
) {
    if let Some(Operation { kind, name }) = operation {
        if let Some(name) = name {
            span.record("graphql.operation.name", name.as_str());
        }

        span.record("graphql.operation.type", kind.to_string().as_str());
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

/// The `db.query` span of one statement (OpenTelemetry's database client
/// conventions), named after its operation, e.g. `SELECT`.
pub(crate) fn query_span(schema: &Schema, op: &driver::Operation) -> tracing::Span {
    use tracing::field::Empty;

    let span = span!(
        "db.query",
        otel.name = Empty,
        otel.kind = "client",
        db.system.name = "postgresql",
        db.operation.name = Empty,
        db.query.text = Empty,
    );

    if span.is_disabled() {
        return span;
    }

    let text = match op {
        driver::Operation::QuerySql(q) => sql_bridge::sql_of(schema, q.stmt.clone()),
        driver::Operation::RawSql(q) => crate::engine::overdue::unmarked(&q.sql).to_owned(),
        op => {
            span.record("otel.name", op.name());
            span.record("db.operation.name", op.name());
            return span;
        }
    };

    let operation = text.split_whitespace().next().unwrap_or("").to_uppercase();
    span.record("otel.name", operation.as_str());
    span.record("db.operation.name", operation.as_str());
    span.record("db.query.text", text.as_str());
    span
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
