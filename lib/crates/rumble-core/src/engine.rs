//! The built [`Engine`]: runs GraphQL operations and announces changes. The
//! transports add their entry points in their own modules.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_graphql::parser::types::OperationType;
use async_graphql::{Request, Response, SDLExportOptions, ServerError};
use futures_util::future::{Either, select};
use futures_util::stream::{self, BoxStream};
use futures_util::{Stream, StreamExt};
use tracing::Instrument;

use crate::document::{self, Prepared, ValidateOnly};
use crate::pubsub::{Change, ChangeKind};
use crate::session::{Refresh, Transport};
use crate::shared::Shared;
use crate::telemetry::Parent;
use crate::{
    Ctx, Error, ErrorCode, HttpConfig, Json, Limits, McpCallHook, Meta, Session, errors_ext, graphql, multiplex,
    pubsub, rest, sql_bridge, telemetry, ui, webhook,
};

/// A built engine, ready to serve requests. Cloning is cheap.
#[derive(Clone)]
pub struct Engine {
    /// The database, models, abilities and limits, which every session uses too.
    pub(crate) shared: Arc<Shared>,

    /// The GraphQL schema, which runs every request, those of REST and MCP
    /// included.
    pub(crate) schema: async_graphql::dynamic::Schema,

    /// Whether clients see the messages of internal errors, and who gets them
    /// reported.
    pub(crate) errors: graphql::ErrorConfig,

    /// The routes, keys and scalars of the schema, worked out once at startup
    /// for REST, MCP and webhooks.
    pub(crate) api: Arc<rest::Api>,

    /// The webhook subscriptions running now, by their id.
    pub(crate) webhooks: webhook::Hooks,

    /// The settings of CORS, GraphiQL, REST, MCP and compression.
    pub(crate) http: Arc<HttpConfig>,

    /// The host's function that sees every MCP tool call, e.g. for an audit log.
    pub(crate) mcp_call_hook: Option<McpCallHook>,

    /// The count of running subscriptions, their lifetime and the groups that
    /// share their runs.
    pub(crate) subscriptions: Arc<Subscriptions>,

    /// The files of GraphiQL and the API reference; `None` serves neither page.
    pub(crate) ui: Option<ui::Assets>,
}

/// Running subscriptions, their lifetime and their sharing.
pub(crate) struct Subscriptions {
    /// Ends every subscription after this long; `None` lets them run on.
    pub(crate) max_lifetime: Option<Duration>,

    /// How many run now, counted by [`RunningGuard`].
    pub(crate) running: AtomicUsize,

    /// Whether equal subscriptions share their runs.
    pub(crate) multiplex: bool,

    /// The groups of subscriptions sharing their runs now.
    pub(crate) groups: multiplex::Groups,

    /// The host's own subscription fields, of which every event counts.
    pub(crate) own_fields: HashSet<String>,
}

/// Counts a subscription as running until it is dropped, which happens with the
/// subscription's stream.
pub(crate) struct RunningGuard(Arc<Subscriptions>);

impl RunningGuard {
    pub(crate) fn new(s: &Arc<Subscriptions>) -> Self {
        s.running.fetch_add(1, Ordering::Relaxed);
        Self(s.clone())
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The operation of a document that a request runs.
#[derive(Clone)]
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
        &self.shared.meta
    }

    /// CORS, GraphiQL and REST as set up.
    pub fn http_config(&self) -> &HttpConfig {
        &self.http
    }

    /// The schema in SDL.
    pub fn sdl(&self) -> String {
        self.schema.sdl_with_options(SDLExportOptions::new().include_specified_by())
    }

    /// Starts a request for the caller described by `ctx`.
    pub fn session(&self, ctx: Ctx) -> Arc<Session> {
        self.session_via(ctx, Transport::Direct)
    }

    /// Starts a request that arrived through `transport` (reported as
    /// `rumble.transport` in traces).
    pub fn session_via(&self, ctx: Ctx, transport: Transport) -> Arc<Session> {
        Arc::new(Session::new(self.shared.clone(), ctx, transport, None))
    }

    /// A session whose query subscriptions build the context again with `refresh`
    /// before each run, so they follow the caller's current rights (a
    /// revoked token ends them). Subscriptions get one on every transport.
    pub fn session_refreshing(&self, ctx: Ctx, transport: Transport, refresh: Refresh) -> Arc<Session> {
        Arc::new(Session::new(self.shared.clone(), ctx, transport, Some(refresh)))
    }

    /// Which operation a request runs. The request keeps the parsed document,
    /// so the schema does not parse it again. `None` for a document that is
    /// going to be refused.
    pub(crate) fn operation(&self, request: &mut Request) -> Option<Operation> {
        self.operation_within(request, self.shared.limits.max_document_bytes)
    }

    fn operation_within(&self, request: &mut Request, max_bytes: Option<usize>) -> Option<Operation> {
        let wanted = request.operation_name.clone();
        let document = document::read(request, max_bytes).ok()?;
        let (name, operation) = document::selected(document, wanted.as_deref())?;
        Some(Operation { kind: operation.node.ty, name: name.map(|n| n.to_string()) })
    }

    /// The limits on the documents of a transport; `None` where rumble writes
    /// them itself.
    fn document_limits(&self, transport: Transport) -> Option<&Limits> {
        (!transport.selects_itself()).then_some(&self.shared.limits)
    }

    /// Checks the document of a request and rewrites its operation (see
    /// [`document`]). async-graphql checks the document as the client wrote it
    /// first when the operation is another one afterwards.
    async fn prepare(&self, request: &mut Request, limits: Option<&Limits>) -> Result<Prepared, Vec<ServerError>> {
        let refused = |e: ServerError| vec![e];
        let max_bytes = limits.and_then(|limits| limits.max_document_bytes);
        let document = document::read(request, max_bytes).map_err(refused)?.clone();
        document::check_size(&document, limits).map_err(refused)?;
        document::check_variable_types(&document, self.schema.registry()).map_err(refused)?;

        let rewritten = document::rewrite(request, &document, self.schema.registry());
        let used = match &rewritten {
            Some(Ok(rewritten)) if rewritten.unchanged => &[][..],
            Some(Ok(rewritten)) => &rewritten.used,
            _ => &[],
        };

        let unchanged = matches!(&rewritten, Some(Ok(rewritten)) if rewritten.unchanged);
        if !unchanged {
            let mut check = Request::new(request.query.clone()).variables(request.variables.clone());
            check.operation_name = request.operation_name.clone();
            check.set_parsed_query(document);

            let mut errors = self.schema.execute(check.data(ValidateOnly)).await.errors;
            errors.retain(|e| !document::is_used_after_all(e, used));

            if !errors.is_empty() {
                return Err(errors);
            }
        }

        match rewritten {
            Some(rewritten) => Ok(rewritten.map_err(refused)?.prepared),
            None => Err(vec![ServerError::new("the document has no operation to run", None)]),
        }
    }

    /// Executes a GraphQL request.
    pub async fn execute(&self, session: Arc<Session>, request: impl Into<Request>) -> Response {
        let limits = self.document_limits(session.transport);
        let trace = session.errors.clone();
        let mut request = request.into();
        let operation = self.operation_within(&mut request, limits.and_then(|limits| limits.max_document_bytes));
        let span = telemetry::operation_span(&session, &request, operation.as_ref(), Parent::Current);
        let query = operation.is_some_and(|o| o.kind == OperationType::Query);
        let timeout = self.shared.limits.query_timeout.filter(|_| query);
        let run = async {
            let prepared = match self.prepare(&mut request, limits).await {
                Ok(prepared) => prepared,
                Err(errors) => return Response::from_errors(errors),
            };

            let mut response = self.schema.execute(prepared.request().data(session)).await;
            errors_ext::collect(&trace, &mut response);
            prepared.clean(&mut response);
            response
        };

        let run = run.instrument(span.clone());
        let mut response = match timeout {
            Some(timeout) => match select(Box::pin(run), self.shared.runtime.sleep(timeout)).await {
                Either::Left((response, _)) => response,
                Either::Right(_) => failure("the query took too long", ErrorCode::Timeout.name()),
            },
            None => run.await,
        };

        span.in_scope(|| self.finish(&trace, &span, &mut response));
        response
    }

    /// Executes a GraphQL request that may be a subscription: one response
    /// for a query or mutation, one per change for a subscription. Results of
    /// a query subscription equal to the one before are left out.
    pub fn execute_stream(&self, session: Arc<Session>, request: impl Into<Request>) -> BoxStream<'static, Response> {
        let this = self.clone();
        let mut request = request.into();
        let limits = self.document_limits(session.transport).cloned();
        let max_bytes = limits.as_ref().and_then(|limits| limits.max_document_bytes);
        let operation = self.operation_within(&mut request, max_bytes);
        let Some(operation) = operation.filter(|o| o.kind == OperationType::Subscription) else {
            return stream::once(async move { this.execute(session, request).await }).boxed();
        };

        let trace = session.errors.clone();
        let span = telemetry::operation_span(&session, &request, Some(&operation), Parent::Current);
        let results = stream::once(async move {
            let prepared = match this.prepare(&mut request, limits.as_ref()).await {
                Ok(prepared) => prepared,
                Err(errors) => return stream::once(async { Response::from_errors(errors) }).boxed(),
            };

            let distinct = !prepared.root_fields().any(|field| this.subscriptions.own_fields.contains(field));
            let spec = multiplex::Spec::new(&request, operation, prepared);
            let results = this.limited(this.multiplexed(session, spec));
            if distinct { without_repeats(results).boxed() } else { results }
        });

        let this = self.clone();
        telemetry::in_span(span.clone(), results.flatten().boxed())
            .map(move |mut response| {
                span.in_scope(|| this.finish(&trace, &span, &mut response));
                trace.lock().unwrap().reset();
                response
            })
            .boxed()
    }

    /// A subscription counted while it runs, ended after the lifetime.
    pub(crate) fn limited(
        &self,
        stream: impl Stream<Item = Response> + Send + 'static,
    ) -> BoxStream<'static, Response> {
        let guard = RunningGuard::new(&self.subscriptions);
        let lifetime = self.subscriptions.max_lifetime.map(|max| self.shared.runtime.sleep(max));

        // counted until the stream ends or is dropped
        stream::unfold(Some((stream.boxed(), lifetime, guard)), |running| async move {
            let (mut stream, mut lifetime, guard) = running?;
            let next = match &mut lifetime {
                Some(lifetime) => match select(stream.next(), lifetime).await {
                    Either::Left((next, _)) => next,
                    Either::Right(_) => {
                        let message = "The subscription reached its lifetime; subscribe again.";
                        return Some((failure(message, SUBSCRIPTION_EXPIRED), None));
                    }
                },
                None => stream.next().await,
            };

            Some((next?, Some((stream, lifetime, guard))))
        })
        .boxed()
    }

    /// The id other instances know this one by (see [`crate::Builder::instance`]).
    pub fn instance(&self) -> &str {
        &self.shared.instance
    }

    /// The request and document limits in effect.
    pub fn limits(&self) -> &Limits {
        &self.shared.limits
    }

    /// Groups of subscriptions sharing their runs now.
    pub fn shared_subscription_groups(&self) -> usize {
        self.subscriptions.groups.len()
    }

    /// Subscriptions running now (query subscriptions and subscription fields, on
    /// every transport), e.g. to watch for leaks.
    pub fn active_subscriptions(&self) -> usize {
        self.subscriptions.running.load(Ordering::Relaxed)
    }

    /// Completes a response's errors: paths and null propagation, internal
    /// errors logged, reported and masked. The operation `span` fails with
    /// the first error's real message. Runs inside that span, so reports can
    /// name its trace.
    pub(crate) fn finish(&self, trace: &Mutex<errors_ext::ErrorTrace>, span: &tracing::Span, response: &mut Response) {
        errors_ext::leave_out(trace, &mut response.data, &mut response.errors);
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
        self.shared.pubsub.publish(Change::any(self.model_name(table)));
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

        self.shared.pubsub.publish(Change { model: self.model_name(table), rows: Some((kind, keys)) });
    }

    /// The model a database table (or model name) belongs to, so changes
    /// can be announced by either.
    pub(crate) fn model_name(&self, table: &str) -> String {
        if self.shared.meta.by_name(table).is_ok() {
            return table.to_owned();
        }

        let schema = self.shared.db.schema();

        self.shared
            .meta
            .models()
            .find(|m| sql_bridge::split_table_name(&schema.table_for(m.id).name).1 == table)
            .map_or_else(|| table.to_owned(), |m| m.name.clone())
    }

    /// Delivers a change another instance announced, as its message (see
    /// [`pubsub`]).
    pub fn notify(&self, message: &str) {
        self.shared.pubsub.receive(&self.shared.instance, message);
    }

    /// Runs SQL through Toasty's raw SQL path (setup, seeding).
    pub async fn raw(&self, sql: &str) -> Result<u64, Error> {
        let mut db = self.shared.executor().await?;
        Ok(toasty::sql::statement(sql).exec(&mut *db).await?)
    }
}

/// Leaves out each response equal to the one before.
fn without_repeats(responses: BoxStream<'static, Response>) -> impl Stream<Item = Response> + Send {
    let mut last: Option<Response> = None;

    responses.filter(move |response| {
        let same = last.as_ref().is_some_and(|l| l.data == response.data && l.errors == response.errors);
        if !same {
            last = Some(clone_response(response));
        }

        futures_util::future::ready(!same)
    })
}

pub(crate) fn clone_response(r: &Response) -> Response {
    let mut out = Response::new(r.data.clone());
    out.errors = r.errors.clone();
    out
}
