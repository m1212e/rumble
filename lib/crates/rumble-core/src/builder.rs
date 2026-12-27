//! [`Builder`]: what a host configures before the [`Engine`] serves.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use toasty_core::driver::Driver;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use crate::abilities::{AiHidden, Compiled};
use crate::engine::Subscriptions;
use crate::meta::ColumnHints;
use crate::pubsub::exchange;
use crate::session::Inner;
use crate::{
    Catalog, Ctx, Engine, Error, HttpConfig, McpCallHook, Meta, PubSubBackend, Registry, Runtime, SchemaConfig,
    TelemetryConfig, change_feed, graphql, pubsub, random_id, rest, scalars, sql_bridge, ui,
};

/// Decides from the request context whether the caller is an AI.
pub type AiDetect = Arc<dyn Fn(&Ctx) -> bool + Send + Sync>;

/// The engine's configuration. [`Builder::finish`] builds the [`Engine`].
pub struct Builder {
    pub(crate) db: toasty::Db,
    pub(crate) meta: Arc<Meta>,

    /// Runs background tasks and timers.
    pub runtime: Runtime,

    pub abilities: Registry,
    pub schema: SchemaConfig,

    /// Caps list reads that ask for no limit.
    pub default_limit: Option<i64>,

    /// The action generated reads check.
    pub read_action: String,

    /// Sees every change this instance makes (see [`pubsub`]).
    pub on_change: Option<pubsub::Forward>,

    /// What operation spans carry (see [`crate::telemetry`]).
    pub telemetry: TelemetryConfig,

    /// The id other instances know this one by, in pubsub messages and as
    /// `rumble.instance` on spans (default: random).
    pub instance: String,

    /// CORS, GraphiQL, REST and MCP for the HTTP handlers.
    pub http: HttpConfig,

    /// Shares changes with other instances.
    pub pubsub: Option<Arc<dyn PubSubBackend>>,

    /// Tells AI callers apart (requests over MCP always are).
    pub ai_detect: Option<AiDetect>,

    /// Ends every subscription after this long with [`crate::SUBSCRIPTION_EXPIRED`].
    pub max_subscription_lifetime: Option<Duration>,

    /// Collects the changes that arrive within this window into one run of
    /// a query subscription (default 100 ms).
    pub subscription_debounce: Option<Duration>,

    /// Lets equal query subscriptions share their runs (default on).
    pub multiplex_subscriptions: bool,

    /// The files of GraphiQL and the API reference; `None` serves neither page.
    pub ui_assets: Option<ui::Assets>,

    /// Follows writes made outside rumble through Postgres logical decoding.
    pub change_feed: Option<change_feed::ChangeFeed>,

    /// Sees every MCP tool call with the caller's context, e.g. for an
    /// audit log of what agents did.
    pub on_mcp_call: Option<McpCallHook>,

    /// Whether the driver can run a transaction on a connection of its own
    /// (default true). Writes then happen entirely or not at all; without,
    /// a refused write is undone by a compensating statement.
    pub atomic_writes: bool,

    /// What happens to related rows of a deleted one is up to the foreign keys
    /// of the database. Without it Toasty deletes them too.
    pub foreign_keys_decide: bool,
}

impl Builder {
    /// Starts from a connected Toasty database.
    pub fn new(db: toasty::Db, runtime: Runtime) -> Result<Self, Error> {
        Self::with_names(db, &HashMap::new(), &ColumnHints::default(), runtime)
    }

    /// Connects through `driver` to the models described by a catalog.
    pub async fn from_catalog(catalog: &Catalog, driver: impl Driver, runtime: Runtime) -> Result<Self, Error> {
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
        Ok(Self { foreign_keys_decide: true, ..Self::with_names(db, &names, &hints, runtime)? })
    }

    /// `names` overrides the names models are addressed by.
    fn with_names(
        db: toasty::Db,
        names: &HashMap<ModelId, String>,
        hints: &ColumnHints,
        runtime: Runtime,
    ) -> Result<Self, Error> {
        let meta = Meta::from_schema(&db.schema().app, names, hints)?;
        let mut schema = SchemaConfig { search: Some(graphql::Search::default()), ..Default::default() };
        scalars::register(&mut schema.types);
        // an embedded `Address` takes the place of the built-in type
        meta.embedded_names().for_each(|name| schema.types.remove(name));

        Ok(Self {
            db,
            meta: Arc::new(meta),
            runtime,
            abilities: Registry::default(),
            schema,
            default_limit: None,
            read_action: "read".into(),
            on_change: None,
            telemetry: TelemetryConfig::default(),
            instance: random_id(),
            http: HttpConfig::default(),
            pubsub: None,
            ai_detect: None,
            max_subscription_lifetime: None,
            subscription_debounce: Some(Duration::from_millis(100)),
            multiplex_subscriptions: true,
            ui_assets: None,
            change_feed: None,
            on_mcp_call: None,
            atomic_writes: true,
            foreign_keys_decide: false,
        })
    }

    pub fn meta(&self) -> &Arc<Meta> {
        &self.meta
    }

    pub fn model(&self, name: &str) -> Result<ModelId, Error> {
        Ok(self.meta.by_name(name)?.id)
    }

    /// Discloses the API's structure: answers introspection, serves the
    /// OpenAPI document and GraphiQL, shows internal error messages and lifts the document limits.
    pub fn disclose_api(&mut self) {
        self.schema.limits = std::mem::take(&mut self.schema.limits).lift_document_limits();
        self.schema.errors.mask = false;
        self.http.graphiql = true;
    }

    /// Limits a relation to the related rows `filter` matches, wherever it is
    /// read or filtered by.
    pub fn filter_relation(&mut self, model: ModelId, relation: &str, filter: Expr) -> Result<(), Error> {
        Arc::make_mut(&mut self.meta).filter_relation(model, relation, filter)
    }

    /// Builds the schema: the engine is ready to serve.
    pub fn finish(self) -> Result<Engine, Error> {
        self.check()?;

        let schema = graphql::build(self.meta.clone(), &self.schema)?;
        let search = graphql::search_columns(&self.meta, &self.schema)?;
        let access = self.abilities.compile(&self.meta)?;
        let ai_hidden = self.abilities.compile_ai_hidden(&self.meta)?;
        let ai_hide = ai_hide(&self.meta, &self.schema, &ai_hidden);
        let keys = rest::keys(&self.meta, &self.schema.objects);
        let mcp_tools = self.schema.mutation_fields.iter().filter(|f| f.mcp).map(|f| f.name.clone()).collect();

        // transactions rumble opens hold a connection each: no more at once
        // than the driver allows
        let tx_slots = self.db.driver().max_connections().unwrap_or(10).max(1);

        let errors = self.schema.errors;
        let report = errors.report.clone();
        let forward = match &self.pubsub {
            Some(backend) => Some(exchange::forward(
                backend.clone(),
                self.on_change,
                self.instance.clone(),
                &self.runtime,
                report.clone(),
            )),
            None => self.on_change,
        };

        let inner = Arc::new(Inner {
            db: self.db,
            meta: self.meta,
            abilities: Arc::new(Compiled { access, app_filters: self.abilities.compile_app_filters(), ai_hidden }),
            default_limit: self.default_limit,
            read_action: self.read_action,
            search,
            search_threshold: self.schema.search.and_then(|s| s.threshold),
            search_ready: Default::default(),
            pubsub: pubsub::PubSub::new(forward),
            telemetry: self.telemetry,
            instance: self.instance,
            limits: self.schema.limits,
            ai_detect: self.ai_detect,
            runtime: self.runtime,
            debounce: self.subscription_debounce,
            tx_connections: Default::default(),
            tx_slots: Arc::new(tokio::sync::Semaphore::new(tx_slots)),
            atomic_writes: self.atomic_writes,
            foreign_keys_decide: self.foreign_keys_decide,
            batcher: Default::default(),
        });

        if let Some(backend) = self.pubsub {
            exchange::listen(backend, &inner, report.clone());
        }

        if let Some(feed) = self.change_feed {
            change_feed::start(&inner, feed, report);
        }

        Ok(Engine {
            routes: Arc::new(rest::routes(schema.registry())),
            keys: Arc::new(keys),
            schema,
            inner,
            errors,
            webhooks: Default::default(),
            http: Arc::new(self.http),
            ai_hide: Arc::new(ai_hide),
            mcp_call_hook: self.on_mcp_call,
            mcp_tools: Arc::new(mcp_tools),
            subscriptions: Arc::new(Subscriptions {
                max_lifetime: self.max_subscription_lifetime,
                active: Default::default(),
                multiplex: self.multiplex_subscriptions,
                groups: Default::default(),
            }),
            ui: self.ui_assets,
        })
    }

    /// Refuses options that contradict each other or make no sense.
    fn check(&self) -> Result<(), Error> {
        if let Some(threshold) = self.schema.search.as_ref().and_then(|s| s.threshold)
            && !(0.0..=1.0).contains(&threshold)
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

        Ok(())
    }
}

/// The GraphQL types and fields hidden from AI callers.
fn ai_hide(meta: &Meta, schema: &SchemaConfig, hidden: &HashMap<ModelId, AiHidden<usize>>) -> rest::Hide {
    let mut hide = rest::Hide::default();
    for object in &schema.objects {
        match hidden.get(&object.model) {
            Some(AiHidden::Model) => {
                hide.types.insert(object.type_name.clone());
                hide.types.extend(graphql::input_names(&object.type_name));
            }
            Some(AiHidden::Columns(columns)) => {
                let m = meta.model(object.model);
                for c in m.columns.iter().filter(|c| columns.contains(&c.index)) {
                    let types = [vec![object.type_name.clone()], graphql::input_names(&object.type_name)].concat();
                    hide.fields.extend(types.into_iter().map(|ty| (ty, c.name.clone())));
                }
            }
            None => {}
        }
    }

    for c in schema.counts.iter().filter(|c| matches!(hidden.get(&c.model), Some(AiHidden::Model))) {
        hide.counts.insert(graphql::count_name(meta, c));
    }

    hide
}
