//! [`Builder`]: what a host configures before the [`Engine`] serves.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use crate::abilities::AiHidden;
use crate::engine::Subscriptions;
use crate::meta::ModelHints;
use crate::pubsub::exchange;
use crate::shared::Shared;
use crate::{
    Callers, Ctx, Engine, Error, HttpConfig, McpCallHook, Meta, PubSubBackend, Registry, Runtime, SchemaConfig,
    TelemetryConfig, change_feed, graphql, pubsub, random_id, rest, scalars, ui,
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
    /// (default true). Guarded writes need one, and fail without.
    pub atomic_writes: bool,

    /// Tells the driver who each statement runs for.
    pub callers: Option<Callers>,
}

impl Builder {
    /// Starts from a connected Toasty database.
    pub fn new(db: toasty::Db, runtime: Runtime) -> Result<Self, Error> {
        Self::with_hints(db, &ModelHints::default(), runtime)
    }

    /// Like [`Builder::new`], for a host that makes its models at runtime and
    /// knows more about them than the Toasty schema says.
    pub fn with_hints(db: toasty::Db, hints: &ModelHints, runtime: Runtime) -> Result<Self, Error> {
        let meta = Meta::from_schema(&db.schema().app, hints)?;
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
            callers: None,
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
    pub fn finish(mut self) -> Result<Engine, Error> {
        self.check()?;

        // the type of a table takes the place of the built-in one
        if self.schema.objects.iter().any(|object| object.type_name == "Address") {
            self.schema.types.objects.remove("Address");
        }

        for scalar in graphql::enum_scalars(&self.meta) {
            if self.schema.types.has(&scalar.name) {
                return Err(Error::new(format!(
                    "an enum of the database has the name of another type: `{}`",
                    scalar.name
                )));
            }

            self.schema.types.scalars.insert(scalar.name.clone(), scalar);
        }

        let schema = graphql::build(self.meta.clone(), &self.schema)?;
        let search = graphql::search_columns(&self.meta, &self.schema)?;
        let abilities = self.abilities.compile(&self.meta)?;
        let hidden_from_ai = hidden_from_ai(&self.meta, &self.schema, &abilities.ai_hidden);
        let scalars = std::mem::take(&mut self.schema.types.scalars);
        let api = rest::Api {
            routes: rest::routes(schema.registry(), &self.schema.mutation_fields),
            keys: rest::keys(&self.meta, &self.schema.objects),
            scalars: scalars.into_iter().filter_map(|(name, scalar)| Some((name, scalar.json_schema?))).collect(),
            hidden_from_ai,
        };

        let own_fields =
            |o: &graphql::ObjectConfig| o.fields.iter().map(|f| (o.model, f.name.clone())).collect::<Vec<_>>();
        let custom_fields = self.schema.objects.iter().flat_map(own_fields).collect();

        // transactions rumble opens hold a connection each: no more at once
        // than the driver allows
        // one connection stays free for the rules and filters that ask the
        // database while a transaction waits for them
        let tx_slots = self.db.driver().max_connections().unwrap_or(10).saturating_sub(1).max(1);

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

        // members of a group may be callers of different databases
        let apart = self.callers.as_ref().is_some_and(|callers| callers.apart);

        let shared = Arc::new(Shared {
            db: self.db,
            callers: self.callers,
            meta: self.meta,
            abilities: Arc::new(abilities),
            default_limit: self.default_limit,
            read_action: self.read_action,
            search,
            search_threshold: self.schema.search.and_then(|s| s.threshold),
            search_ready: Default::default(),
            custom_fields,
            pubsub: pubsub::PubSub::new(forward),
            followers: Default::default(),
            telemetry: self.telemetry,
            instance: self.instance,
            limits: self.schema.limits,
            ai_detect: self.ai_detect,
            runtime: self.runtime,
            debounce: self.subscription_debounce,
            tx_connections: Default::default(),
            tx_slots: Arc::new(tokio::sync::Semaphore::new(tx_slots)),
            atomic_writes: self.atomic_writes,
            batcher: Default::default(),
        });

        if let Some(backend) = self.pubsub {
            exchange::listen(backend, &shared, report.clone());
        }

        if let Some(feed) = self.change_feed {
            change_feed::start(&shared, feed, report);
        }

        Ok(Engine {
            api: Arc::new(api),
            schema,
            shared,
            errors,
            webhooks: Default::default(),
            http: Arc::new(self.http),
            mcp_call_hook: self.on_mcp_call,
            subscriptions: Arc::new(Subscriptions {
                max_lifetime: self.max_subscription_lifetime,
                running: Default::default(),
                multiplex: self.multiplex_subscriptions && !apart,
                groups: Default::default(),
                own_fields: self.schema.subscription_fields.into_iter().map(|field| field.name).collect(),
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
fn hidden_from_ai(meta: &Meta, schema: &SchemaConfig, hidden: &HashMap<ModelId, AiHidden<usize>>) -> rest::Hide {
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
