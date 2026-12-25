//! The built [`Engine`]: runs GraphQL operations and announces changes. The
//! transports add their entry points in their own modules.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_graphql::parser::types::OperationType;
use async_graphql::{Request, Response, ServerError};
use futures_util::future::{Either, select};
use futures_util::stream::{self, BoxStream};
use futures_util::{FutureExt, Stream, StreamExt};
use tracing::Instrument;

use crate::guard::tokens;
use crate::pubsub::{Change, ChangeKind};
use crate::session::{Inner, Refresh};
use crate::telemetry::Parent;
use crate::{
    Ctx, Error, ErrorCode, HttpConfig, Json, Limits, McpCallHook, Meta, Session, errors_ext, graphql, multiplex,
    pubsub, rest, sql_bridge, telemetry, ui, webhook,
};

/// A built engine, ready to serve requests. Cloning is cheap.
#[derive(Clone)]
pub struct Engine {
    pub(crate) inner: Arc<Inner>,
    pub(crate) schema: async_graphql::dynamic::Schema,
    pub(crate) errors: graphql::ErrorConfig,
    pub(crate) routes: Arc<Vec<rest::Route>>,
    pub(crate) keys: Arc<rest::Keys>,
    pub(crate) webhooks: webhook::Hooks,
    pub(crate) http: Arc<HttpConfig>,

    /// What generated selections leave out for AI callers.
    pub(crate) ai_hide: Arc<rest::Hide>,

    /// Sees every MCP tool call.
    pub(crate) mcp_call_hook: Option<McpCallHook>,

    /// Mutation fields offered as MCP tools one by one.
    pub(crate) mcp_tools: Arc<HashSet<String>>,

    pub(crate) subscriptions: Arc<Subscriptions>,
    pub(crate) ui: Option<ui::Assets>,
}

/// Running subscriptions, their lifetime and their sharing.
pub(crate) struct Subscriptions {
    pub(crate) max_lifetime: Option<Duration>,
    pub(crate) active: AtomicUsize,
    pub(crate) multiplex: bool,
    pub(crate) groups: multiplex::Groups,
}

/// Counts a subscription while it runs.
pub(crate) struct Active(Arc<Subscriptions>);

impl Active {
    pub(crate) fn new(s: &Arc<Subscriptions>) -> Self {
        s.active.fetch_add(1, Ordering::Relaxed);
        Self(s.clone())
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The operation of a document that a request runs.
pub(crate) struct Operation {
    pub kind: OperationType,
    pub name: Option<String>,
}

/// The error a subscription ends with when it reached its lifetime.
pub const SUBSCRIPTION_EXPIRED: &str = "SUBSCRIPTION_EXPIRED";

/// What the client reads in place of an internal error.
const MASKED: &str = "Unexpected error.";

/// A response of one error with a code.
fn failure(message: &str, code: &str) -> Response {
    let mut error = ServerError::new(message, None);
    let mut extensions = async_graphql::ErrorExtensionValues::default();
    extensions.set("code", code);
    error.extensions = Some(extensions);
    Response::from_errors(vec![error])
}

impl Engine {
    pub fn meta(&self) -> &Meta {
        &self.inner.meta
    }

    /// CORS, GraphiQL and REST as set up.
    pub fn http_config(&self) -> &HttpConfig {
        &self.http
    }

    /// The schema in SDL.
    pub fn sdl(&self) -> String {
        self.schema.sdl()
    }

    /// Starts a request for the caller described by `ctx`.
    pub fn session(&self, ctx: Ctx) -> Arc<Session> {
        self.session_via(ctx, "direct")
    }

    /// Starts a request that arrived through `transport` (reported as
    /// `rumble.transport` in traces).
    pub fn session_via(&self, ctx: Ctx, transport: &'static str) -> Arc<Session> {
        Arc::new(Session::new(self.inner.clone(), ctx, transport, None))
    }

    /// A session whose query subscriptions build the context again with `refresh`
    /// before each run, so they follow the caller's current rights (a
    /// revoked token ends them). Subscriptions get one on every transport.
    pub fn session_refreshing(&self, ctx: Ctx, transport: &'static str, refresh: Refresh) -> Arc<Session> {
        Arc::new(Session::new(self.inner.clone(), ctx, transport, Some(refresh)))
    }

    /// Which operation a request runs. The request keeps the parsed document,
    /// so the schema does not parse it again. `None` for a document the schema
    /// will refuse, one with too many tokens included.
    pub(crate) fn operation(&self, request: &mut Request) -> Option<Operation> {
        if self.inner.limits.max_tokens.is_some_and(|max| tokens(&request.query, max) > max) {
            return None;
        }

        let wanted = request.operation_name.clone();
        let document = request.parsed_query().ok()?;
        let (name, operation) = document
            .operations
            .iter()
            .find(|(name, _)| wanted.is_none() || name.map(|n| n.as_str()) == wanted.as_deref())?;

        Some(Operation { kind: operation.node.ty, name: name.map(|n| n.to_string()) })
    }

    pub(crate) fn operation_span(
        &self,
        session: &Session,
        request: &Request,
        operation: Option<&Operation>,
        parent: Parent,
    ) -> tracing::Span {
        let inner = &self.inner;
        telemetry::operation_span(&inner.telemetry, request, operation, session.transport, &inner.instance, parent)
    }

    /// Executes a GraphQL request.
    pub async fn execute(&self, session: Arc<Session>, request: impl Into<Request>) -> Response {
        let trace = session.errors.clone();
        let mut request = request.into();
        let operation = self.operation(&mut request);
        let span = self.operation_span(&session, &request, operation.as_ref(), Parent::Current);
        let query = operation.is_some_and(|o| o.kind == OperationType::Query);
        let timeout = self.inner.limits.query_timeout.filter(|_| query);
        let run = self.schema.execute(request.data(session)).instrument(span.clone());
        let mut response = match timeout {
            Some(timeout) => match select(Box::pin(run), self.inner.runtime.sleep(timeout)).await {
                Either::Left((response, _)) => response,
                Either::Right(_) => failure("the query took too long", ErrorCode::Timeout.name()),
            },
            None => run.await,
        };

        span.in_scope(|| self.finish(&trace, &span, &mut response));
        response
    }

    /// Executes a GraphQL request that may be a subscription: one response
    /// for a query or mutation, one per change for a subscription. Responses
    /// equal to the one before are left out.
    pub fn execute_stream(&self, session: Arc<Session>, request: impl Into<Request>) -> BoxStream<'static, Response> {
        let this = self.clone();
        let trace = session.errors.clone();
        let mut request = request.into();
        let operation = self.operation(&mut request);
        let span = self.operation_span(&session, &request, operation.as_ref(), Parent::Current);
        let stream = if operation.is_some_and(|o| o.kind == OperationType::Subscription) {
            self.limited(self.shared(session, multiplex::Spec::of(&request)))
        } else {
            self.schema.execute_stream(request.data(session)).boxed()
        };

        let mut last: Option<Response> = None;

        telemetry::in_span(span.clone(), stream)
            .filter_map(move |mut response| {
                span.in_scope(|| this.finish(&trace, &span, &mut response));
                *trace.lock().unwrap() = Default::default();

                let same = last.as_ref().is_some_and(|l| l.data == response.data && l.errors == response.errors);
                let out = if same {
                    None
                } else {
                    last = Some(clone_response(&response));
                    Some(response)
                };

                async move { out }
            })
            .boxed()
    }

    /// A subscription counted while it runs, ended after the lifetime.
    pub(crate) fn limited(
        &self,
        stream: impl Stream<Item = Response> + Send + 'static,
    ) -> BoxStream<'static, Response> {
        let active = Active::new(&self.subscriptions);
        let stream = match self.subscriptions.max_lifetime {
            Some(max) => {
                let timer = self.inner.runtime.sleep(max).shared();
                let end = stream::once(timer.clone())
                    .map(|_| failure("The subscription reached its lifetime; subscribe again.", SUBSCRIPTION_EXPIRED));

                stream.take_until(timer).chain(end).boxed()
            }
            None => stream.boxed(),
        };

        // counted until the stream ends or is dropped
        stream::unfold((stream, Some(active)), |(mut stream, mut active)| async move {
            match stream.next().await {
                Some(r) => Some((r, (stream, active))),
                None => {
                    active.take();
                    None
                }
            }
        })
        .boxed()
    }

    /// The id other instances know this one by (see [`crate::Builder::instance`]).
    pub fn instance(&self) -> &str {
        &self.inner.instance
    }

    /// The request and document limits in effect.
    pub fn limits(&self) -> &Limits {
        &self.inner.limits
    }

    /// Groups of subscriptions sharing their runs now.
    pub fn shared_subscription_groups(&self) -> usize {
        self.subscriptions.groups.len()
    }

    /// Subscriptions running now (query subscriptions and subscription fields, on
    /// every transport), e.g. to watch for leaks.
    pub fn active_subscriptions(&self) -> usize {
        self.subscriptions.active.load(Ordering::Relaxed)
    }

    /// Completes a response's errors: paths and null propagation, internal
    /// errors logged, reported and masked. The operation `span` fails with
    /// the first error's real message. Runs inside that span, so reports can
    /// name its trace.
    pub(crate) fn finish(&self, trace: &Mutex<errors_ext::ErrorTrace>, span: &tracing::Span, response: &mut Response) {
        let Some(first) = response.errors.first() else { return };
        telemetry::fail(span, &first.message);
        errors_ext::propagate(trace, &mut response.data, &mut response.errors);

        for e in &mut response.errors {
            let internal = match e.extensions.as_mut() {
                Some(ext) if ext.get(graphql::INTERNAL).is_some() => {
                    ext.unset(graphql::INTERNAL);
                    true
                }
                _ => false,
            };

            if internal {
                tracing::error!(error = %e.message, "internal error");

                if let Some(report) = &self.errors.report {
                    report(&Error::internal(e.message.clone()));
                }

                if self.errors.mask {
                    e.message = MASKED.into();
                }
            }
        }
    }

    /// The status and message answering a request whose context failed;
    /// internal errors are reported and masked like any other.
    pub(crate) fn context_failure(&self, e: &Error) -> (u16, String) {
        if !e.is_internal() {
            return (e.context_status(), e.message().to_owned());
        }

        tracing::error!(error = %e, "the request context failed");

        if let Some(report) = &self.errors.report {
            report(e);
        }

        let message = if self.errors.mask { MASKED } else { e.message() };
        (e.context_status(), message.to_owned())
    }

    /// Announces that rows of `table` changed outside the engine, e.g. by raw
    /// SQL, so every query subscription reading it runs again. Forwarded like the
    /// engine's own writes. When you know the rows, [`Engine::updated`],
    /// [`Engine::inserted`] and [`Engine::deleted`] re-run only the query
    /// subscriptions they concern.
    pub fn changed(&self, table: &str) {
        self.inner.pubsub.publish(Change::any(self.model_name(table)));
    }

    /// Announces updates of these rows (by primary key; an array of values
    /// for composite keys): query subscriptions holding one of them run again, and
    /// list queries they may now enter.
    pub fn updated<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.changed_rows(table, ChangeKind::Update, keys);
    }

    /// Announces new rows: query subscriptions they may enter run again.
    pub fn inserted<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.changed_rows(table, ChangeKind::Insert, keys);
    }

    /// Announces deleted rows: query subscriptions holding one of them run again.
    pub fn deleted<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.changed_rows(table, ChangeKind::Delete, keys);
    }

    /// Announces a change of these rows of `table`.
    pub fn changed_rows<K: Into<Json>>(&self, table: &str, kind: ChangeKind, keys: impl IntoIterator<Item = K>) {
        let keys = keys
            .into_iter()
            .map(|k| match k.into() {
                Json::Array(values) => pubsub::key_text(&values),
                single => pubsub::key_text(&[single]),
            })
            .collect();

        self.inner.pubsub.publish(Change { model: self.model_name(table), rows: Some((kind, keys)) });
    }

    /// The model a database table (or model name) belongs to, so changes
    /// can be announced by either.
    pub(crate) fn model_name(&self, table: &str) -> String {
        if self.inner.meta.by_name(table).is_ok() {
            return table.to_owned();
        }

        let schema = self.inner.db.schema();

        self.inner
            .meta
            .models()
            .find(|m| sql_bridge::split_table_name(&schema.table_for(m.id).name).1 == table)
            .map_or_else(|| table.to_owned(), |m| m.name.clone())
    }

    /// Delivers a change another instance announced, as its message (see
    /// [`pubsub`]).
    pub fn notify(&self, message: &str) {
        self.inner.pubsub.receive(&self.inner.instance, message);
    }

    /// Runs SQL through Toasty's raw SQL path (setup, seeding).
    pub async fn raw(&self, sql: &str) -> Result<u64, Error> {
        let mut db = self.inner.db.clone();
        Ok(toasty::sql::statement(sql).exec(&mut db).await?)
    }
}

pub(crate) fn clone_response(r: &Response) -> Response {
    let mut out = Response::new(r.data.clone());
    out.errors = r.errors.clone();
    out
}
