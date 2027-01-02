//! The built [`Engine`], which runs GraphQL operations. The transports add their
//! entry points in their own modules.

use std::sync::{Arc, Mutex};

use async_graphql::parser::types::{ExecutableDocument, OperationType};
use async_graphql::{Request, Response, SDLExportOptions, ServerError};
use futures_util::StreamExt;
use futures_util::future::{Either, select};
use futures_util::stream::{self, BoxStream};
use tracing::Instrument;

use crate::engine::document::{self, Operation, Prepared, RowBound};
use crate::engine::error::INTERNAL_SERVER_ERROR;
use crate::engine::session::{Refresh, Transport};
use crate::engine::shared::Shared;
use crate::engine::subscriptions::Subscriptions;
use crate::engine::telemetry::Parent;
use crate::engine::{
    Ctx, Error, ErrorCode, HttpConfig, JointGrants, Limits, McpCallHook, Meta, Session, errors_ext, graphql, multiplex,
    rest, telemetry, ui,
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

    /// The settings of CORS, GraphiQL, REST, MCP and compression.
    pub(crate) http: Arc<HttpConfig>,

    /// The host's function that sees every MCP tool call, e.g. for an audit log.
    pub(crate) mcp_call_hook: Option<McpCallHook>,

    /// The count of running subscriptions, their lifetime and the groups that
    /// share their runs.
    pub(crate) subscriptions: Arc<Subscriptions>,

    /// The files of GraphiQL and the API reference; `None` serves neither page.
    pub(crate) ui: Option<ui::Assets>,

    /// Goes to the next session, which the request at hand gets.
    pub(crate) known: Option<Known>,
}

/// What the joint rule said about a caller before there was a session: it
/// decides which engine a request gets.
#[derive(Clone)]
pub(crate) struct Known {
    pub ctx: Ctx,
    pub is_ai: bool,
    pub granted: Arc<JointGrants>,
}

impl Known {
    /// Whether it is about this very caller.
    pub fn is_of(&self, ctx: &Ctx, is_ai: bool) -> bool {
        Arc::ptr_eq(&self.ctx, ctx) && self.is_ai == is_ai
    }
}

/// What the client reads in place of an internal error.
const MASKED: &str = "Unexpected error.";

/// A response of one error with a code.
pub(crate) fn failure(message: &str, code: &str) -> Response {
    let mut error = ServerError::new(message, None);
    let mut extensions = async_graphql::ErrorExtensionValues::default();
    extensions.set("code", code);
    error.extensions = Some(extensions);
    Response::from_errors(vec![error])
}

impl Engine {
    /// Whether `other` is this one.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    pub fn meta(&self) -> &Meta {
        &self.shared.meta
    }

    /// Whether an AI calls with this context.
    pub(crate) fn is_ai(&self, ctx: &Ctx, transport: Transport) -> bool {
        transport == Transport::Mcp || self.shared.ai_detect.as_ref().is_some_and(|detect| detect(ctx))
    }

    /// The answer to a GraphQL request that no engine could be found for.
    pub(crate) fn never_chosen(&self, e: &Error) -> Response {
        if e.is_internal() {
            tracing::error!(error = %e, "the API for this request could not be built");
            return failure(&self.conceal(e), INTERNAL_SERVER_ERROR);
        }

        Response::from_errors(vec![graphql::server_error(e.clone())])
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
        Arc::new(Session::new(self.clone(), ctx, transport, None))
    }

    /// A session whose query subscriptions build the context again with `refresh`
    /// before each run, so they follow the caller's current rights (a
    /// revoked token ends them). Subscriptions get one on every transport.
    pub fn session_refreshing(&self, ctx: Ctx, transport: Transport, refresh: Refresh) -> Arc<Session> {
        Arc::new(Session::new(self.clone(), ctx, transport, Some(refresh)))
    }

    /// Which operation a request of a client runs, or the answer when its
    /// document is refused whoever sent it: it has a syntax error or asks for
    /// too much. What the schema refuses only shows when it runs, as strangers
    /// could guess the names of fields by it. The request keeps the parsed
    /// document, so the schema does not parse it again.
    pub(crate) fn operation(
        &self,
        request: &mut Request,
        transport: Transport,
    ) -> (Option<Operation>, Result<(), Response>) {
        let limits = Some(&self.shared.limits);
        let read = self.document(request).cloned();
        let operation = read.as_ref().ok().and_then(|d| Operation::of(d, request.operation_name.as_deref()));
        let checked = read.and_then(|document| document::check_size(&document, limits));
        let refused = checked.map_err(|e| self.refused(request, operation.as_ref(), transport, e));
        (operation, refused)
    }

    /// The document in a request of a client, which keeps it, or what is wrong with
    /// its form.
    pub(crate) fn document<'r>(&self, request: &'r mut Request) -> Result<&'r ExecutableDocument, ServerError> {
        document::read(request, Some(&self.shared.limits))
    }

    /// The answer to a document that is refused before there is a session.
    fn refused(
        &self,
        request: &Request,
        operation: Option<&Operation>,
        transport: Transport,
        error: ServerError,
    ) -> Response {
        let span = telemetry::operation_span(&self.shared, transport, request, operation, Parent::Current);
        let mut response = Response::from_errors(vec![error]);
        span.in_scope(|| self.finish(&Mutex::default(), &span, &mut response));
        response
    }

    /// The limits on the documents of a transport; `None` where rumble writes
    /// them itself.
    fn document_limits(&self, transport: Transport) -> Option<&Limits> {
        (!transport.selects_itself()).then_some(&self.shared.limits)
    }

    /// The rows a document with these `limits` can return at most.
    fn row_bound(&self, limits: Option<&Limits>) -> Option<RowBound> {
        RowBound::new(limits?, self.shared.abilities.default_limit)
    }

    /// Tells, once, of a document that production would refuse.
    fn note_refused_in_production(&self, name: Option<&str>, prepared: &Prepared, limits: Option<&Limits>) {
        // rumble's own documents have no limits
        let Some(limits) = limits.and(self.shared.production_limits.as_ref()) else { return };
        let rows = self.row_bound(Some(limits));
        let Some(refusal) = document::refused_by(&self.schema, prepared, limits, rows.as_ref()) else { return };

        let fields = prepared.root_fields().map(|field| format!("`{field}`")).collect::<Vec<_>>().join(", ");
        let which = name.map_or(format!("a query of {fields}"), |name| format!("the operation `{name}`"));
        if self.shared.warnings.is_new(format!("refused {which}")) {
            self.shared.warnings.say(&format!(
                "{which} only runs because this is development, production refuses it (\"{}\"). Ask for less, or \
                 allow more with the option `limits`.",
                refusal.message
            ));
        }
    }

    /// Executes a GraphQL request.
    pub async fn execute(&self, session: Arc<Session>, request: impl Into<Request>) -> Response {
        let limits = self.document_limits(session.transport);
        let (trace, answer) = (session.errors.clone(), session.answer.clone());
        let mut request = request.into();
        let document = document::read(&mut request, limits).cloned();
        let operation = document.as_ref().ok().and_then(|d| Operation::of(d, request.operation_name.as_deref()));
        let span =
            telemetry::operation_span(&self.shared, session.transport, &request, operation.as_ref(), Parent::Current);
        let kind = operation.map(|o| o.kind);
        let is_mutation = kind == Some(OperationType::Mutation);
        let timeout = self.shared.limits.query_timeout.filter(|_| kind == Some(OperationType::Query));
        let run = async {
            let rows = self.row_bound(limits);
            let prepared = match document::prepare(&self.schema, &request, document, limits, rows.as_ref()).await {
                Ok(prepared) => prepared,
                Err(errors) => return Response::from_errors(errors),
            };

            self.note_refused_in_production(request.operation_name.as_deref(), &prepared, limits);
            let mut response = self.schema.execute(prepared.request().data(session)).await;
            errors_ext::collect(&trace, &mut response);
            prepared.clean(&mut response);
            answer.check(&mut response, is_mutation);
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
        let document = document::read(&mut request, limits.as_ref()).cloned();
        let operation = document.as_ref().ok().and_then(|d| Operation::of(d, request.operation_name.as_deref()));
        let Some(operation) = operation.filter(|o| o.kind == OperationType::Subscription) else {
            return stream::once(async move { this.execute(session, request).await }).boxed();
        };

        let trace = session.errors.clone();
        let span =
            telemetry::operation_span(&self.shared, session.transport, &request, Some(&operation), Parent::Current);
        let results = stream::once(async move {
            let rows = this.row_bound(limits.as_ref());
            let prepared =
                match document::prepare(&this.schema, &request, document, limits.as_ref(), rows.as_ref()).await {
                    Ok(prepared) => prepared,
                    Err(errors) => return stream::once(async { Response::from_errors(errors) }).boxed(),
                };

            this.note_refused_in_production(request.operation_name.as_deref(), &prepared, limits.as_ref());
            let distinct = !prepared.root_fields().any(|field| this.subscriptions.own_fields.contains(field));
            let spec = multiplex::Spec::new(&request, operation, prepared);
            this.limited(this.multiplexed(session, spec, distinct))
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

    /// The id other instances know this one by (see [`crate::engine::Builder::instance`]).
    pub fn instance(&self) -> &str {
        &self.shared.instance
    }

    /// The request and document limits in effect.
    pub fn limits(&self) -> &Limits {
        &self.shared.limits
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
            if let Some(internal) = graphql::take_internal(e) {
                tracing::error!(error = %internal, field = internal.path(), "internal error");
                e.message = self.conceal(&internal);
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
        (e.context_status(), self.conceal(e))
    }

    /// Reports an internal error; what the client reads of it.
    pub(crate) fn conceal(&self, e: &Error) -> String {
        if let Some(report) = &self.errors.report {
            report(e);
        }

        if self.errors.mask { MASKED.to_owned() } else { e.message().to_owned() }
    }

    /// Runs SQL through Toasty's raw SQL path (setup, seeding).
    pub async fn raw(&self, sql: &str) -> Result<u64, Error> {
        let mut db = self.shared.executor().await?;
        Ok(toasty::sql::statement(sql).exec(&mut *db).await?)
    }
}
