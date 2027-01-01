//! [`Builder`]: what a host configures before the [`Engine`] serves.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_graphql::dynamic::Schema;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use crate::engine::abilities::{AiHidden, Compiled, missing_rules};
use crate::engine::batch::{Batcher, SharedReads};
use crate::engine::loader::FuzzySearch;
use crate::engine::meta::ModelHints;
use crate::engine::overdue::{self, Overdue, RunApart};
use crate::engine::pubsub::exchange;
use crate::engine::shared::Shared;
use crate::engine::subscriptions::Subscriptions;
use crate::engine::tx::Transactions;
use crate::engine::warnings::Warnings;
use crate::engine::{
    Callers, Ctx, Engine, Error, HttpConfig, Limits, McpCallHook, Meta, PubSubBackend, ReadDatabaseError, Registry,
    Runtime, SchemaConfig, TelemetryConfig, change_feed, graphql, indexes, pubsub, random_id, rest, scalars, ui,
};

/// Decides from the request context whether the caller is an AI.
pub type AiDetect = Arc<dyn Fn(&Ctx) -> bool + Send + Sync>;

/// Tells the developer something.
pub type Warn = Arc<dyn Fn(&str) + Send + Sync>;

/// What [`Builder::default_limit`] starts with.
pub const DEFAULT_LIMIT: i64 = 100;

/// The engine's configuration. [`Builder::finish`] builds the [`Engine`].
pub struct Builder {
    pub(crate) db: toasty::Db,
    pub(crate) meta: Arc<Meta>,

    /// Runs background tasks and timers.
    pub runtime: Runtime,

    pub abilities: Registry,
    pub schema: SchemaConfig,

    /// The most rows a list returns to a client, whatever it asks for; `None`
    /// for no limit. The limit of a rule takes its place.
    pub default_limit: Option<i64>,

    /// The action generated reads check.
    pub read_action: String,

    /// Sees every change this instance makes (see [`pubsub`]).
    pub on_change: Option<pubsub::Forward>,

    /// What operation spans carry (see [`crate::engine::telemetry`]).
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

    /// Ends every subscription after this long with [`crate::engine::SUBSCRIPTION_EXPIRED`].
    pub max_subscription_lifetime: Option<Duration>,

    /// Collects the changes that arrive within this window into one run of
    /// a query subscription (default 100 ms).
    pub subscription_debounce: Option<Duration>,

    /// Lets equal query subscriptions share their runs (default on).
    pub multiplex_subscriptions: bool,

    /// Which reads go to the database together; `None` sends each on its own.
    pub shared_reads: Option<SharedReads>,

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

    /// Gets what is probably a mistake in the configuration, but may be meant
    /// (default: `tracing::warn!`).
    pub warn: Warn,

    /// Warns of relations whose tables have no index to find the related rows
    /// by (default on).
    pub missing_index_warnings: bool,

    /// The limits of production where [`SchemaConfig::limits`] has fewer, as in
    /// development. Documents beyond them run, and are told of.
    pub production_limits: Option<Limits>,

    /// Runs what ends the reads that take longer than the query timeout
    /// (default: over a new connection of the driver). Without it, Postgres
    /// goes on with them after the caller got the error.
    pub run_apart: Option<RunApart>,

    /// Reads the errors of the driver (default: none). Without it, writes that
    /// break a constraint fail with an internal error.
    pub read_database_error: ReadDatabaseError,

    /// Where changes go, once the first one was announced.
    forward: Option<pubsub::Forward>,

    /// The names of tables that have no model here but in another engine of the
    /// same instance, by schema and table: the change feed tells of them as well.
    pub(crate) other_tables: Option<change_feed::OtherTables>,

    /// The engine whose pubsub and transactions it uses.
    sibling: Option<Engine>,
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
        let mut schema = SchemaConfig::default();
        scalars::register(&mut schema.types);
        // an embedded `Address` takes the place of the built-in type
        meta.embedded_names().for_each(|name| schema.types.remove(name));

        Ok(Self {
            run_apart: Some(overdue::with_driver(db.clone())),
            db,
            meta: Arc::new(meta),
            runtime,
            abilities: Registry::default(),
            schema,
            default_limit: Some(DEFAULT_LIMIT),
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
            shared_reads: Some(SharedReads::default()),
            ui_assets: None,
            change_feed: None,
            on_mcp_call: None,
            atomic_writes: true,
            callers: None,
            missing_index_warnings: true,
            production_limits: None,
            read_database_error: |_| None,
            forward: None,
            other_tables: None,
            sibling: None,
            warn: Arc::new(|message| tracing::warn!("{message}")),
        })
    }

    pub fn meta(&self) -> &Arc<Meta> {
        &self.meta
    }

    pub fn model(&self, name: &str) -> Result<ModelId, Error> {
        Ok(self.meta.by_name(name)?.id)
    }

    /// Serves next to `engine` for the same instance: both share the pubsub, so
    /// that the subscriptions of both hear of every change over one connection to
    /// other instances, and the transactions that may be open at once.
    pub fn beside(&mut self, engine: &Engine) {
        self.instance = engine.shared.instance.clone();
        self.sibling = Some(engine.clone());
    }

    /// The models as Toasty has them.
    #[cfg(feature = "runtime-schema")]
    pub(crate) fn app_schema(&self) -> &toasty_core::schema::app::Schema {
        &self.db.schema().app
    }

    /// Limits a relation to the related rows `filter` matches, wherever it is
    /// read or filtered by.
    pub fn filter_relation(&mut self, model: ModelId, relation: &str, filter: Expr) -> Result<(), Error> {
        Arc::make_mut(&mut self.meta).filter_relation(model, relation, filter)
    }

    /// Builds the schema: the engine is ready to serve.
    pub fn finish(mut self) -> Result<Engine, Error> {
        self.check()?;

        self.settle_type_names()?;

        let schema = graphql::build(self.meta.clone(), &self.schema)?;
        let search = self.fuzzy_search()?;
        let abilities = self.compile_abilities()?;
        let api = Arc::new(self.api(&schema, &abilities.ai_hidden));
        let sibling = self.sibling.take();
        let pubsub = self.pubsub(sibling.as_ref());
        let transactions = self.transactions(sibling.as_ref());
        let subscriptions = self.subscriptions(sibling.as_ref());
        let overdue = self.overdue();
        let errors = self.schema.errors;
        let report = errors.report.clone();

        let shared = Arc::new(Shared {
            overdue,
            transactions,
            db: self.db,
            callers: self.callers,
            meta: self.meta,
            abilities: Arc::new(abilities),
            read_action: self.read_action,
            search,
            custom_fields: custom_fields(&self.schema.objects),
            pubsub,
            followers: Default::default(),
            telemetry: self.telemetry,
            instance: self.instance,
            limits: self.schema.limits,
            production_limits: self.production_limits,
            api_docs: self.schema.api_docs,
            ai_detect: self.ai_detect,
            runtime: self.runtime,
            debounce: self.subscription_debounce,
            batcher: self.shared_reads.map(Batcher::new),
            warnings: Warnings::new(self.warn),
            read_database_error: self.read_database_error,
        });

        shared.check_statements()?;
        shared.check_search();
        indexes::check(&shared, &self.schema.objects, self.missing_index_warnings);

        if let Some(feed) = self.change_feed {
            change_feed::start(&shared, feed, self.other_tables, report);
        }

        Ok(Engine {
            api,
            schema,
            shared,
            errors,
            http: Arc::new(self.http),
            mcp_call_hook: self.on_mcp_call,
            subscriptions: Arc::new(subscriptions),
            ui: self.ui_assets,
            known: None,
        })
    }

    fn subscriptions(&self, sibling: Option<&Engine>) -> Subscriptions {
        // members of a group may be callers of different databases
        let apart = self.callers.as_ref().is_some_and(|callers| callers.apart);
        let of_sibling = sibling.map(|engine| &engine.subscriptions);

        Subscriptions {
            max_lifetime: self.max_subscription_lifetime,
            ended: tokio::sync::watch::Sender::new(false),
            running: of_sibling.map(|there| there.running.clone()).unwrap_or_default(),
            multiplex: self.multiplex_subscriptions && !apart,
            groups: of_sibling.map(|there| there.groups.clone()).unwrap_or_default(),
            own_fields: self.schema.subscription_fields.iter().map(|field| field.name.clone()).collect(),
        }
    }

    fn transactions(&self, sibling: Option<&Engine>) -> Arc<Transactions> {
        match sibling {
            Some(sibling) => sibling.shared.transactions.clone(),
            None => Arc::new(Transactions::new(self.db.driver(), self.atomic_writes)),
        }
    }

    /// Delivers the changes to the subscriptions of the engine, and those of
    /// other instances.
    fn pubsub(&mut self, sibling: Option<&Engine>) -> Arc<pubsub::PubSub> {
        let pubsub = sibling.map(|engine| engine.shared.pubsub.clone()).unwrap_or_else(|| {
            let pubsub = Arc::new(pubsub::PubSub::new(self.forward()));
            if let Some(backend) = self.pubsub.take() {
                let report = self.schema.errors.report.clone();
                exchange::listen(backend, &pubsub, &self.instance, &self.runtime, report);
            }

            pubsub
        });

        pubsub.add_models(self.meta.models().map(|m| &*m.name));
        pubsub
    }

    /// The rules, ready to resolve. Warns of the tables they leave out, and
    /// refuses counts that would silently go past an application filter.
    fn compile_abilities(&self) -> Result<Compiled, Error> {
        let abilities = self.abilities.compile(&self.meta, self.default_limit)?;
        let warnings = missing_rules(&self.meta, &self.schema, &self.read_action, &abilities);
        warnings.iter().for_each(|warning| (self.warn)(warning));

        for count in self.schema.counts.iter().filter(|count| count.is_allowed.is_none()) {
            let action = count.list_action.as_ref().unwrap_or(&self.read_action);
            if [action, &self.read_action].iter().any(|action| abilities.has_app_filter(count.model, action)) {
                let table = &self.meta.model(count.model).name;
                return Err(Error::new(format!(
                    "a count of `{table}` includes the rows its app level filter drops: \
                     say with `isAllowed` (Rust: `is_allowed`) who may count them"
                )));
            }
        }

        Ok(abilities)
    }

    fn fuzzy_search(&self) -> Result<FuzzySearch, Error> {
        Ok(FuzzySearch {
            columns: graphql::search_columns(&self.meta, &self.schema)?,
            threshold: self.schema.search.as_ref().and_then(|s| s.threshold),
            trigrams: Default::default(),
        })
    }

    /// Ends the reads that take longer than the query timeout.
    fn overdue(&self) -> Option<Overdue> {
        let timeout = self.schema.limits.query_timeout.filter(|timeout| !timeout.is_zero())?;
        Some(Overdue::new(timeout, self.run_apart.clone()?, self.runtime.clone()))
    }

    /// Decides between types of the same name.
    fn settle_type_names(&mut self) -> Result<(), Error> {
        let types = &mut self.schema.types;

        // the type of a table takes the place of the built-in one
        if self.schema.objects.iter().any(|object| object.type_name == "Address") {
            types.objects.remove("Address");
        }

        for scalar in graphql::enum_scalars(&self.meta) {
            if types.has(&scalar.name) {
                let name = &scalar.name;
                return Err(Error::new(format!("an enum of the database has the name of another type: `{name}`")));
            }

            types.scalars.insert(scalar.name.clone(), scalar);
        }

        Ok(())
    }

    /// What REST, MCP and webhooks need to know of the built `schema`.
    fn api(&mut self, schema: &Schema, ai_hidden: &HashMap<ModelId, AiHidden<usize>>) -> rest::Api {
        let scalars = std::mem::take(&mut self.schema.types.scalars);
        rest::Api {
            routes: rest::routes(schema.registry(), &self.schema.mutation_fields),
            keys: rest::keys(&self.meta, &self.schema.objects),
            scalars: scalars.into_iter().filter_map(|(name, scalar)| Some((name, scalar.json_schema?))).collect(),
            hidden_from_ai: hidden_from_ai(&self.meta, &self.schema, ai_hidden),
        }
    }

    /// Where the changes of this instance go: to the other instances, and to
    /// the host.
    pub(crate) fn forward(&mut self) -> Option<pubsub::Forward> {
        if self.forward.is_none() {
            self.forward = match self.pubsub.clone() {
                None => self.on_change.clone(),
                Some(backend) => {
                    let (on_change, report) = (self.on_change.clone(), self.schema.errors.report.clone());
                    Some(exchange::forward(backend, on_change, self.instance.clone(), &self.runtime, report))
                }
            };
        }

        self.forward.clone()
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

fn custom_fields(objects: &[graphql::ObjectConfig]) -> HashSet<(ModelId, String)> {
    let fields = objects.iter().flat_map(|object| object.fields.iter().map(|field| (object.model, field.name.clone())));
    fields.collect()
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
