//! rumble: a GraphQL API with row and column level abilities, generated from
//! your Toasty models.
//!
//! One engine serves the Rust crate and, compiled to wasm, the TypeScript
//! package. Hosts supply the database driver, the request context and their
//! own resolvers; rumble builds the schema, resolves abilities and runs every
//! query through Toasty.

pub mod abilities;
#[cfg(feature = "axum")]
pub mod axum;
mod batch;
pub mod catalog;
pub mod change_feed;
mod error;
mod errors_ext;
pub mod fields;
pub mod filter;
pub mod graphql;
mod guard;
pub mod http;
pub mod loader;
pub mod mcp;
pub mod meta;
mod multiplex;
pub mod options;
mod plan;
pub mod pubsub;
pub mod rest;
pub mod scalars;
mod session;
pub mod setup;
pub mod sql_bridge;
pub mod telemetry;
#[cfg(feature = "tower")]
pub mod tower;
mod tx;
pub mod typed;
pub mod types;
pub mod ui;
pub mod value;
pub mod webhook;
pub mod where_input;
pub mod ws;

use std::collections::HashMap;
use std::sync::Arc;

use toasty_core::driver::Driver;
use toasty_core::schema::app::ModelId;

pub use abilities::{AppFilter, BoxFuture, Ctx, Grant, Outcome, Registry, Rule, RuleId};
pub use async_graphql;
pub use catalog::Catalog;
pub use error::Error;
pub use fields::{Args, Id, InputType, OutputType, Raw};
pub use graphql::{
    CountConfig, CustomField, ErrorConfig, Limits, McpTool, ObjectConfig, Output, QueryConfig, ResolveParams, Resolver,
    SchemaConfig, Search, SearchColumns, Subscriber, SubscriptionDef,
};
pub use http::{Body, Cors, HttpConfig, HttpRequest, HttpResponse};
pub use mcp::{McpCall, McpCallHook, McpConfig, McpOAuth};
pub use meta::Meta;
pub use options::{Options, Toggle};
pub use pubsub::PubSubBackend;
pub use rest::RestConfig;
pub use rumble_derive::{Args, Enum, Input, Output};
pub use serde_json::{Map as JsonMap, Value as Json};
pub use session::Session;
pub use setup::{ErrorReport, Setup, rumble};
pub use telemetry::TelemetryConfig;
pub use toasty_core::stmt::{Expr, Value};
pub use tx::Transaction;
pub use typed::{Action, Actions, FieldBuilder, Resolve, RuleBuilder, SubscriptionBuilder, context};
pub use webhook::{Termination, WebhookConfig};
pub use ws::WsOutput;

use abilities::Compiled;
use session::Inner;

/// Collects abilities, objects and fields before the schema is built. Get
/// one from [`rumble()`], finish it with [`Builder::finish`].
pub struct Builder {
    db: toasty::Db,
    meta: Arc<Meta>,
    pub abilities: Registry,
    pub schema: SchemaConfig,
    pub default_limit: Option<i64>,
    pub read_action: String,
    /// Sees every change this instance makes, to share it with other
    /// instances (see [`pubsub`]).
    pub on_change: Option<pubsub::Forward>,
    /// What operation spans carry (see [`telemetry`]).
    pub telemetry: TelemetryConfig,
    /// The id other instances know this one by, in pubsub messages and as
    /// `rumble.instance` on spans (default: random).
    pub instance: String,
    /// CORS, GraphiQL and REST for the HTTP handlers.
    pub http: HttpConfig,
    /// Shares changes with other instances.
    pub pubsub: Option<Arc<dyn PubSubBackend>>,
    /// Tells AI callers apart (requests over MCP always are).
    pub ai_detect: Option<AiDetect>,
    /// Ends subscriptions after this long (see [`Options`]).
    pub max_subscription_lifetime: Option<std::time::Duration>,
    /// Waits, for subscription lifetimes and query subscription windows (default:
    /// tokio's timer; hosts without one, like wasm, pass theirs).
    pub sleep: Option<webhook::Sleep>,
    /// Runs shared query subscriptions in the background (default: `tokio::spawn`).
    pub spawn: Option<webhook::Spawn>,
    /// Lets equal query subscriptions share their runs (default on).
    pub multiplex_subscriptions: bool,
    /// The files of GraphiQL and the API reference (compiled in with the
    /// feature `ui`; `None` serves neither page).
    pub ui_assets: Option<ui::Assets>,
    /// Follows writes made outside rumble through Postgres logical decoding
    /// (see [`change_feed`]).
    pub change_feed: Option<change_feed::ChangeFeed>,
    /// Collects the changes that arrive within this window into one run of
    /// a query subscription (default 100 ms).
    pub subscription_debounce: Option<std::time::Duration>,
    /// Sees every MCP tool call with the caller's context, e.g. for an
    /// audit log of what agents did.
    pub on_mcp_call: Option<mcp::McpCallHook>,
    /// Milliseconds since the Unix epoch (default: the system clock; hosts
    /// without one, like wasm, pass theirs). Dates MCP confirmations.
    pub clock: Option<Clock>,
    /// Whether the driver can run a transaction on a connection of its own
    /// (default true). Writes then happen entirely or not at all; without,
    /// a refused write is undone by a compensating statement.
    pub atomic_writes: bool,
}

/// Milliseconds since the Unix epoch.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

fn default_clock() -> Option<Clock> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        Some(Arc::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64() * 1000.0)
                .unwrap_or(0.0)
        }))
    }
    #[cfg(target_arch = "wasm32")]
    {
        None
    }
}

/// Decides from the request context whether the caller is an AI.
pub type AiDetect = Arc<dyn Fn(&Ctx) -> bool + Send + Sync>;

impl Builder {
    /// Starts from a connected Toasty database. `names` overrides the names
    /// models are addressed by (see [`Meta::from_schema`]).
    pub fn new(db: toasty::Db, names: &HashMap<ModelId, String>) -> Result<Self, Error> {
        Self::with_hints(db, names, &meta::ColumnHints::default())
    }

    fn with_hints(db: toasty::Db, names: &HashMap<ModelId, String>, hints: &meta::ColumnHints) -> Result<Self, Error> {
        let meta = Meta::from_schema(&db.schema().app, names, hints)?;
        Ok(Self {
            db,
            meta: Arc::new(meta),
            abilities: Registry::default(),
            schema: {
                let mut schema = SchemaConfig::default();
                scalars::register(&mut schema.types);
                schema
            },
            default_limit: None,
            read_action: "read".into(),
            on_change: None,
            telemetry: TelemetryConfig::default(),
            instance: pubsub::instance_id(),
            http: HttpConfig::default(),
            pubsub: None,
            ai_detect: None,
            max_subscription_lifetime: None,
            sleep: default_sleep(),
            spawn: default_spawn(),
            multiplex_subscriptions: true,
            change_feed: None,
            ui_assets: ui::embedded(),
            subscription_debounce: Some(std::time::Duration::from_millis(100)),
            on_mcp_call: None,
            clock: default_clock(),
            atomic_writes: true,
        })
    }

    /// Connects through `driver` to the models described by a catalog.
    pub async fn from_catalog(catalog: &Catalog, driver: impl Driver) -> Result<Self, Error> {
        let (models, names, hints) = catalog.build()?;
        let mut builder = toasty::Db::builder();
        builder
            .models(models)
            .pool_health_check_interval(None)
            .pool_wait_timeout(None)
            .pool_create_timeout(None)
            // the driver caps it (`Driver::max_connections`)
            .max_pool_size(64);
        let db = builder.build(sql_bridge::Bridge(driver)).await?;
        Self::with_hints(db, &names, &hints)
    }

    pub fn meta(&self) -> &Arc<Meta> {
        &self.meta
    }

    pub fn model(&self, name: &str) -> Result<ModelId, Error> {
        Ok(self.meta.by_name(name)?.id)
    }

    /// Builds the schema: the engine is ready to serve.
    pub fn finish(self) -> Result<Rumble, Error> {
        let schema = graphql::build(self.meta.clone(), &self.schema)?;
        let errors = self.schema.errors.clone();
        let search = graphql::search_columns(&self.meta, &self.schema)?;
        if let Some(t) = self.schema.search.as_ref().and_then(|s| s.threshold)
            && !(0.0..=1.0).contains(&t)
        {
            return Err(Error::new("the search threshold must be between 0 and 1"));
        }
        if let Some(cors) = &self.http.cors
            && cors.credentials
            && cors.origins.iter().any(|o| o == "*")
        {
            return Err(Error::new(
                "cors: `*` can't be combined with credentials (any site could act as the signed-in user); list the origins instead",
            ));
        }
        if let Some(mcp) = &self.http.mcp
            && mcp.confirm_secret.is_none()
            && cfg!(target_arch = "wasm32")
        {
            return Err(Error::new("mcp: set `confirmSecret` (e.g. crypto.randomUUID()) to sign confirmations"));
        }
        // transactions rumble opens hold a connection each: no more at once
        // than the driver allows
        let tx_slots = self.db.driver().max_connections().unwrap_or(10).max(1);
        let ai_hidden = self.abilities.compile_ai_hidden(&self.meta)?;
        let ai_hide = Arc::new(ai_hide(&self.meta, &self.schema, &ai_hidden));
        let instance = self.instance;
        let inner = Arc::new(Inner {
            db: self.db,
            meta: self.meta,
            abilities: Arc::new(Compiled {
                access: self.abilities.compile(),
                app_filters: self.abilities.compile_app_filters(),
                ai_hidden,
            }),
            default_limit: self.default_limit,
            read_action: self.read_action,
            search,
            search_threshold: self.schema.search.as_ref().and_then(|s| s.threshold),
            search_ready: Default::default(),
            pubsub: pubsub::PubSub::new(forward(self.on_change, self.pubsub.clone(), &instance, &errors)),
            telemetry: self.telemetry,
            instance: instance.clone(),
            limits: self.schema.limits.clone(),
            ai_detect: self.ai_detect,
            sleep: self.sleep.clone(),
            debounce: self.subscription_debounce,
            tx_connections: Default::default(),
            tx_slots: Arc::new(tokio::sync::Semaphore::new(tx_slots)),
            atomic_writes: self.atomic_writes,
            batcher: Default::default(),
        });
        let routes = Arc::new(rest::routes(schema.registry()));
        let keys = Arc::new(rest::keys(schema.registry()));
        if let Some(backend) = self.pubsub {
            listen(backend, Arc::downgrade(&inner), instance, errors.clone())?;
        }
        if let (Some(feed), Some(spawn), Some(sleep)) = (self.change_feed, &self.spawn, &self.sleep) {
            change_feed::start(&inner, feed, spawn, sleep.clone(), errors.report.clone());
        }
        let mcp_tools =
            Arc::new(self.schema.mutation_fields.iter().filter_map(|f| f.mcp.map(|t| (f.name.clone(), t))).collect());
        let subscriptions = Arc::new(Subscriptions {
            max_lifetime: self.max_subscription_lifetime,
            sleep: self.sleep,
            active: Default::default(),
            spawn: self.spawn,
            multiplex: self.multiplex_subscriptions,
            groups: Default::default(),
        });
        Ok(Rumble {
            inner,
            schema,
            errors,
            routes,
            keys,
            webhooks: Default::default(),
            http: Arc::new(self.http),
            ai_hide,
            mcp_call_hook: self.on_mcp_call,
            mcp_tools,
            mcp_secret: mcp::default_secret(),
            mcp_confirmed: Default::default(),
            clock: self.clock,
            subscriptions,
            ui: self.ui_assets,
        })
    }
}

/// The GraphQL types and fields hidden from AI callers.
fn ai_hide(meta: &Meta, schema: &SchemaConfig, hidden: &HashMap<ModelId, Option<Vec<usize>>>) -> rest::Hide {
    let mut hide = rest::Hide::default();
    for object in &schema.objects {
        match hidden.get(&object.model) {
            Some(None) => {
                hide.types.insert(object.type_name.clone());
            }
            Some(Some(columns)) => {
                let m = meta.model(object.model);
                for c in m.columns.iter().filter(|c| columns.contains(&c.index)) {
                    hide.fields.insert((object.type_name.clone(), c.name.clone()));
                }
            }
            None => {}
        }
    }
    hide
}

/// Sends this instance's changes to `on_change` and the pubsub backend.
fn forward(
    on_change: Option<pubsub::Forward>,
    backend: Option<Arc<dyn PubSubBackend>>,
    instance: &str,
    errors: &graphql::ErrorConfig,
) -> Option<pubsub::Forward> {
    let Some(backend) = backend else { return on_change };
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return on_change };
    let (instance, report) = (instance.to_owned(), errors.report.clone());
    // changes made while a publish is under way go out together next
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    handle.spawn(async move {
        while let Some(first) = rx.recv().await {
            let mut batch = vec![first];
            while let Ok(more) = rx.try_recv() {
                batch.push(more);
            }
            for message in pubsub::pack(&instance, batch) {
                let span = telemetry::span!(
                    parent: None,
                    "rumble.pubsub.publish",
                    rumble.instance = instance.as_str(),
                    messaging.operation.type = "send",
                    rumble.pubsub.changes = message.lines().count(),
                );
                let sent = tracing::Instrument::instrument(backend.publish(message), span.clone()).await;
                if let Err(e) = sent {
                    telemetry::fail(&span, e.message());
                    tracing::error!(parent: &span, error = %e, "pubsub publish failed");
                    if let Some(report) = &report {
                        report(&e);
                    }
                }
            }
        }
    });
    Some(Arc::new(move |change: &str| {
        if let Some(f) = &on_change {
            f(change);
        }
        let _ = tx.send(change.to_owned());
    }))
}

/// Delivers the changes other instances announce.
fn listen(
    backend: Arc<dyn PubSubBackend>,
    inner: std::sync::Weak<Inner>,
    instance: String,
    errors: graphql::ErrorConfig,
) -> Result<(), Error> {
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|_| Error::new("pubsub needs a tokio runtime: call finish() inside one"))?;
    let own = format!("{instance}:");
    let deliver = Arc::new(move |message: &str| {
        let Some(inner) = inner.upgrade() else { return };
        match message.split_once(':') {
            Some((_, changes)) if !message.starts_with(&own) => inner.pubsub.receive(&instance, changes),
            _ => {}
        }
    });
    handle.spawn(async move {
        if let Err(e) = backend.subscribe(deliver).await {
            tracing::error!(error = %e, "pubsub subscription failed");
            if let Some(report) = errors.report {
                report(&e);
            }
        }
    });
    Ok(())
}

/// A built engine, ready to serve requests.
#[derive(Clone)]
pub struct Rumble {
    inner: Arc<Inner>,
    schema: async_graphql::dynamic::Schema,
    errors: graphql::ErrorConfig,
    routes: Arc<Vec<rest::Route>>,
    keys: Arc<rest::Keys>,
    webhooks: webhook::Hooks,
    http: Arc<HttpConfig>,
    /// What generated selections leave out for AI callers.
    ai_hide: Arc<rest::Hide>,
    /// Sees every MCP tool call.
    mcp_call_hook: Option<mcp::McpCallHook>,
    /// Mutation fields offered as MCP tools one by one.
    mcp_tools: Arc<std::collections::HashMap<String, McpTool>>,
    /// Signs MCP confirmation tokens when the config sets no secret.
    mcp_secret: String,
    /// Confirmation tokens used on this instance (each works once).
    mcp_confirmed: Arc<mcp::Used>,
    clock: Option<Clock>,
    subscriptions: Arc<Subscriptions>,
    ui: Option<ui::Assets>,
}

/// Running subscriptions, their lifetime and their sharing.
struct Subscriptions {
    max_lifetime: Option<std::time::Duration>,
    sleep: Option<webhook::Sleep>,
    active: std::sync::atomic::AtomicUsize,
    spawn: Option<webhook::Spawn>,
    multiplex: bool,
    groups: multiplex::Groups,
}

/// Counts a subscription while it runs.
struct Active(Arc<Subscriptions>);

impl Active {
    fn new(s: &Arc<Subscriptions>) -> Self {
        s.active.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(s.clone())
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn default_sleep() -> Option<webhook::Sleep> {
    Some(Arc::new(|d| Box::pin(tokio::time::sleep(d))))
}

#[cfg(target_arch = "wasm32")]
fn default_sleep() -> Option<webhook::Sleep> {
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn default_spawn() -> Option<webhook::Spawn> {
    Some(Arc::new(|f| {
        tokio::spawn(f);
    }))
}

#[cfg(target_arch = "wasm32")]
fn default_spawn() -> Option<webhook::Spawn> {
    None
}

/// The error a subscription ends with when it reached its lifetime.
pub const SUBSCRIPTION_EXPIRED: &str = "SUBSCRIPTION_EXPIRED";

fn expired() -> async_graphql::Response {
    let mut error = async_graphql::ServerError::new("The subscription reached its lifetime; subscribe again.", None);
    let mut ext = async_graphql::ErrorExtensionValues::default();
    ext.set("code", SUBSCRIPTION_EXPIRED);
    error.extensions = Some(ext);
    async_graphql::Response::from_errors(vec![error])
}

impl Rumble {
    pub fn meta(&self) -> &Meta {
        &self.inner.meta
    }

    /// CORS, GraphiQL and REST as set up.
    pub fn http_config(&self) -> &HttpConfig {
        &self.http
    }

    pub(crate) fn http_config_arc(&self) -> Arc<HttpConfig> {
        self.http.clone()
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
    /// revoked token ends them). WebSocket and SSE subscriptions get one.
    pub fn session_refreshing(&self, ctx: Ctx, transport: &'static str, refresh: session::Refresh) -> Arc<Session> {
        Arc::new(Session::new(self.inner.clone(), ctx, transport, Some(refresh)))
    }

    pub(crate) fn operation_span(
        &self,
        session: &Session,
        request: &async_graphql::Request,
        subscribe: bool,
        root: bool,
    ) -> tracing::Span {
        telemetry::operation_span(
            &self.inner.telemetry,
            request,
            session.transport,
            &self.inner.instance,
            subscribe,
            root,
        )
    }

    /// Executes a GraphQL request.
    pub async fn execute(
        &self,
        session: Arc<Session>,
        request: impl Into<async_graphql::Request>,
    ) -> async_graphql::Response {
        use tracing::Instrument;
        let trace = session.errors.clone();
        let request = request.into();
        let span = self.operation_span(&session, &request, false, false);
        let timeout = match (self.inner.limits.query_timeout_ms, &self.inner.sleep) {
            (Some(ms), Some(sleep))
                if http::operation(&request) == Some(async_graphql::parser::types::OperationType::Query) =>
            {
                Some(sleep(std::time::Duration::from_millis(ms)))
            }
            _ => None,
        };
        let run = self.schema.execute(request.data(session)).instrument(span.clone());
        let mut response = match timeout {
            Some(timeout) => match futures_util::future::select(Box::pin(run), timeout).await {
                futures_util::future::Either::Left((response, _)) => response,
                futures_util::future::Either::Right(_) => timed_out(),
            },
            None => run.await,
        };
        span.in_scope(|| self.finish(&trace, &span, &mut response));
        response
    }

    /// Executes a GraphQL request that may be a subscription: one response
    /// for a query or mutation, one per change for a subscription. Responses
    /// equal to the one before are left out.
    pub fn execute_stream(
        &self,
        session: Arc<Session>,
        request: impl Into<async_graphql::Request>,
    ) -> futures_util::stream::BoxStream<'static, async_graphql::Response> {
        use futures_util::StreamExt;
        let this = self.clone();
        let trace = session.errors.clone();
        let request = request.into();
        let subscription = http::operation(&request) == Some(async_graphql::parser::types::OperationType::Subscription);
        let span = self.operation_span(&session, &request, subscription, false);
        let stream = if subscription {
            self.limited(self.shared(session, multiplex::Spec::of(&request)))
        } else {
            self.schema.execute_stream(request.data(session)).boxed()
        };
        let mut last: Option<async_graphql::Response> = None;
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
    fn limited(
        &self,
        stream: impl futures_util::Stream<Item = async_graphql::Response> + Send + 'static,
    ) -> futures_util::stream::BoxStream<'static, async_graphql::Response> {
        use futures_util::StreamExt;
        let active = Active::new(&self.subscriptions);
        let s = &self.subscriptions;
        let stream = match (s.max_lifetime, &s.sleep) {
            (Some(max), Some(sleep)) => {
                let timer = futures_util::FutureExt::shared(sleep(max));
                let end = timer.clone();
                stream.take_until(timer).chain(futures_util::stream::once(end).map(|_| expired())).boxed()
            }
            _ => stream.boxed(),
        };
        // counted until the stream ends or is dropped
        futures_util::stream::unfold((stream, Some(active)), |(mut stream, mut active)| async move {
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

    /// The id other instances know this one by (see [`Builder::instance`]).
    pub fn instance(&self) -> &str {
        &self.inner.instance
    }

    /// The request and document limits in effect.
    pub fn limits(&self) -> &graphql::Limits {
        &self.inner.limits
    }

    /// Groups of subscriptions sharing their runs now.
    pub fn shared_subscription_groups(&self) -> usize {
        self.subscriptions.groups.len()
    }

    /// Subscriptions running now (query subscriptions and subscription fields, on
    /// every transport), e.g. to watch for leaks.
    pub fn active_subscriptions(&self) -> usize {
        self.subscriptions.active.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Completes a response's errors: paths and null propagation, internal
    /// errors logged, reported and masked. The operation `span` fails with
    /// the first error's real message. Runs inside that span, so reports can
    /// name its trace.
    fn finish(
        &self,
        trace: &std::sync::Mutex<errors_ext::ErrorTrace>,
        span: &tracing::Span,
        response: &mut async_graphql::Response,
    ) {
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
                    e.message = "Unexpected error.".into();
                }
            }
        }
    }

    /// Announces that rows of `table` changed outside the engine, e.g. by raw
    /// SQL, so every query subscription reading it runs again. Forwarded like the
    /// engine's own writes. When you know the rows, [`Rumble::updated`],
    /// [`Rumble::inserted`] and [`Rumble::deleted`] re-run only the query
    /// subscriptions they concern.
    pub fn changed(&self, table: &str) {
        self.inner.pubsub.publish(pubsub::Change::any(self.model_name(table)));
    }

    /// Announces updates of these rows (by primary key; an array of values
    /// for composite keys): query subscriptions holding one of them run again, and
    /// list queries they may now enter.
    pub fn updated<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.changed_rows(table, pubsub::ChangeKind::Update, keys);
    }

    /// Announces new rows: query subscriptions they may enter run again.
    pub fn inserted<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.changed_rows(table, pubsub::ChangeKind::Insert, keys);
    }

    /// Announces deleted rows: query subscriptions holding one of them run again.
    pub fn deleted<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.changed_rows(table, pubsub::ChangeKind::Delete, keys);
    }

    /// Announces a change of these rows of `table`.
    pub fn changed_rows<K: Into<Json>>(
        &self,
        table: &str,
        kind: pubsub::ChangeKind,
        keys: impl IntoIterator<Item = K>,
    ) {
        let keys = keys
            .into_iter()
            .map(|k| match k.into() {
                Json::Array(values) => pubsub::key_text(&values),
                single => pubsub::key_text(&[single]),
            })
            .collect();
        self.inner.pubsub.publish(pubsub::Change { model: self.model_name(table), rows: Some((kind, keys)) });
    }

    /// The model a database table (or model name) belongs to, so changes
    /// can be announced by either.
    fn model_name(&self, table: &str) -> String {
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

/// The answer to a query that ran out of time.
fn timed_out() -> async_graphql::Response {
    let mut e = async_graphql::ServerError::new("the query took too long", None);
    let mut ext = async_graphql::ErrorExtensionValues::default();
    ext.set("code", "TIMEOUT");
    e.extensions = Some(ext);
    async_graphql::Response::from_errors(vec![e])
}

pub(crate) fn clone_response(r: &async_graphql::Response) -> async_graphql::Response {
    let mut out = async_graphql::Response::new(r.data.clone());
    out.errors = r.errors.clone();
    out
}
