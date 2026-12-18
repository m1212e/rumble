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
pub mod catalog;
mod error;
mod errors_ext;
pub mod fields;
pub mod filter;
pub mod graphql;
pub mod http;
pub mod loader;
pub mod mcp;
pub mod options;
pub mod meta;
pub mod pubsub;
mod plan;
pub mod webhook;
pub mod rest;
pub mod scalars;
mod session;
pub mod setup;
pub mod types;
pub mod sql_bridge;
pub mod telemetry;
pub mod typed;
pub mod value;
pub mod where_input;
pub mod ws;

use std::collections::HashMap;
use std::sync::Arc;

use toasty_core::driver::Driver;
use toasty_core::schema::app::ModelId;

pub use async_graphql;
pub use abilities::{AppFilter, BoxFuture, Ctx, Grant, Outcome, Registry, Rule, RuleId};
pub use catalog::Catalog;
pub use fields::{Args, Id, InputType, OutputType, Raw};
pub use rumble_derive::{Args, Enum, Input, Output};
pub use serde_json::{Map as JsonMap, Value as Json};
pub use error::Error;
pub use graphql::{
    CountConfig, CustomField, ErrorConfig, Limits, ObjectConfig, Search, SearchColumns, Output, QueryConfig, ResolveParams, Resolver,
    SchemaConfig,
};
pub use rest::RestConfig;
pub use mcp::McpConfig;
pub use options::{Options, Toggle};
pub use setup::{rumble, ErrorReport, Setup};
pub use pubsub::PubSubBackend;
pub use webhook::{Termination, WebhookConfig};
pub use telemetry::{Telemetry, TelemetryConfig};
pub use typed::{context, Action, Actions, FieldBuilder, Resolve, RuleBuilder};
pub use http::{Body, Cors, HttpConfig, HttpRequest, HttpResponse};
pub use ws::WsOutput;
pub use meta::Meta;
pub use session::Session;
pub use toasty_core::stmt::{Expr, Value};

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
    /// Receives spans of operations, ability checks and filters.
    pub telemetry: Option<TelemetryConfig>,
    /// CORS, GraphiQL and REST for the HTTP handlers.
    pub http: HttpConfig,
    /// Shares changes with other instances.
    pub pubsub: Option<Arc<dyn PubSubBackend>>,
    /// Tells AI callers apart (requests over MCP always are).
    pub ai_detect: Option<AiDetect>,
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
            telemetry: None,
            http: HttpConfig::default(),
            pubsub: None,
            ai_detect: None,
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
            .max_pool_size(1);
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
        if let Some(t) = self.schema.search.as_ref().and_then(|s| s.threshold) {
            if !(0.0..=1.0).contains(&t) {
                return Err(Error::new("the search threshold must be between 0 and 1"));
            }
        }
        let ai_hidden = self.abilities.compile_ai_hidden(&self.meta)?;
        let ai_hide = Arc::new(ai_hide(&self.meta, &self.schema, &ai_hidden));
        let instance = pubsub::instance_id();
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
            ai_detect: self.ai_detect,
        });
        let routes = Arc::new(rest::routes(schema.registry()));
        let keys = Arc::new(rest::keys(schema.registry()));
        if let Some(backend) = self.pubsub {
            listen(backend, Arc::downgrade(&inner), instance, errors.clone())?;
        }
        Ok(Rumble { inner, schema, errors, routes, keys, webhooks: Default::default(), http: Arc::new(self.http), ai_hide })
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
    Some(Arc::new(move |table: &str| {
        if let Some(f) = &on_change {
            f(table);
        }
        let (backend, report, message) = (backend.clone(), report.clone(), format!("{instance}:{table}"));
        handle.spawn(async move {
            if let (Err(e), Some(report)) = (backend.publish(message).await, report) {
                report(&e);
            }
        });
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
            Some((_, table)) if !message.starts_with(&own) => inner.pubsub.notify(table),
            _ => {}
        }
    });
    handle.spawn(async move {
        if let (Err(e), Some(report)) = (backend.subscribe(deliver).await, errors.report) {
            report(&e);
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
        Arc::new(Session::new(self.inner.clone(), ctx, transport))
    }

    fn operation_span(&self, session: &Session, request: &async_graphql::Request, stream: bool) -> telemetry::Span {
        let Some(config) = &self.inner.telemetry else {
            return telemetry::Span::none();
        };
        let attrs = telemetry::operation_attrs(config, request, session.transport);
        let subscription = attrs
            .iter()
            .any(|(k, v)| k == "graphql.operation.type" && *v == telemetry::Attr::from("subscription"));
        let name = if stream && subscription { "graphql.subscribe" } else { "graphql.execute" };
        let span = telemetry::Span::start(Some(&config.telemetry), None, name, attrs);
        session.set_span(span.id());
        span
    }

    /// Executes a GraphQL request.
    pub async fn execute(
        &self,
        session: Arc<Session>,
        request: impl Into<async_graphql::Request>,
    ) -> async_graphql::Response {
        let trace = session.errors.clone();
        let request = request.into();
        let mut span = self.operation_span(&session, &request, false);
        let mut response = self.schema.execute(request.data(session)).await;
        self.finish(&trace, &mut response);
        if let Some(e) = response.errors.first() {
            span.fail(e.message.clone());
        }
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
        let mut span = self.operation_span(&session, &request, true);
        let stream = self.schema.execute_stream(request.data(session));
        let mut last: Option<async_graphql::Response> = None;
        stream
            .filter_map(move |mut response| {
                this.finish(&trace, &mut response);
                if let Some(e) = response.errors.first() {
                    span.fail(e.message.clone());
                }
                *trace.lock().unwrap() = Default::default();
                let same = last.as_ref().is_some_and(|l| {
                    l.data == response.data && l.errors == response.errors
                });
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

    /// Error semantics and masking for one response.
    fn finish(&self, trace: &std::sync::Mutex<errors_ext::ErrorTrace>, response: &mut async_graphql::Response) {
        if response.errors.is_empty() {
            return;
        }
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
    /// SQL, so subscriptions reading it run again. Forwarded like the
    /// engine's own writes.
    pub fn changed(&self, table: &str) {
        self.inner.pubsub.publish(&self.model_name(table));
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
            .find(|m| schema.table_for(m.id).name == table)
            .map_or_else(|| table.to_owned(), |m| m.name.clone())
    }

    /// Delivers a change another instance announced (see [`pubsub`]).
    pub fn notify(&self, table: &str) {
        self.inner.pubsub.notify(table);
    }

    /// Runs SQL through Toasty's raw SQL path (setup, seeding).
    pub async fn raw(&self, sql: &str) -> Result<u64, Error> {
        let mut db = self.inner.db.clone();
        Ok(toasty::sql::statement(sql).exec(&mut db).await?)
    }
}

fn clone_response(r: &async_graphql::Response) -> async_graphql::Response {
    let mut out = async_graphql::Response::new(r.data.clone());
    out.errors = r.errors.clone();
    out
}
