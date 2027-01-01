//! What the [`Engine`](crate::engine::Engine), its sessions and its background tasks
//! use together.

use std::collections::HashSet;
use std::sync::Arc;

use toasty_core::schema::app::ModelId;

use crate::engine::abilities::Compiled;
use crate::engine::meta::Meta;

/// Held once per engine: the pubsub, the transaction slots and the batcher
/// only work when every request has the same ones. Background tasks hold it
/// weakly, so they end with the engine.
pub(crate) struct Shared {
    /// The pool for statements outside of transactions, and the schema.
    pub db: toasty::Db,

    /// Tells the driver who each statement runs for, if it has to know.
    pub callers: Option<crate::engine::Callers>,

    /// The models with their columns and relations, as the API names them.
    pub meta: Arc<Meta>,

    /// The rules and application filters by model and action.
    pub abilities: Arc<Compiled>,

    /// The action a read checks unless it names another.
    pub read_action: String,

    pub search: crate::engine::loader::FuzzySearch,

    /// The fields the host wrote itself, by model. They take the place of a
    /// column or relation of the same name.
    pub custom_fields: HashSet<(ModelId, String)>,

    /// Delivers changes to the subscriptions here and forwards them to other
    /// instances.
    pub pubsub: Arc<crate::engine::pubsub::PubSub>,

    /// The models whose rows go or change with those of another.
    pub followers: tokio::sync::OnceCell<crate::engine::foreign_keys::Followers>,

    /// What the spans of operations carry.
    pub telemetry: crate::engine::telemetry::TelemetryConfig,

    /// What clients may ask for, and how long their queries may take.
    pub limits: crate::engine::graphql::Limits,

    /// See [`crate::engine::Builder::production_limits`].
    pub production_limits: Option<crate::engine::graphql::Limits>,

    /// Whether the API shows how it is built (see [`crate::engine::graphql::SchemaConfig::api_docs`]).
    pub api_docs: bool,

    /// See [`crate::engine::Builder::read_database_error`].
    pub read_database_error: crate::engine::ReadDatabaseError,

    /// This instance's id (see [`crate::engine::Builder::instance`]).
    pub instance: String,

    /// Tells AI callers apart, besides requests over MCP.
    pub ai_detect: Option<crate::engine::AiDetect>,

    /// Runs background tasks and timers.
    pub runtime: crate::engine::Runtime,

    /// The window collecting changes into one query subscription run.
    pub debounce: Option<std::time::Duration>,

    pub transactions: crate::engine::tx::Transactions,

    /// Runs reads that end after the query timeout; `None` without one, or
    /// without a connection to end them from.
    pub overdue: Option<crate::engine::overdue::Overdue>,

    /// Collects equal planned reads into one statement.
    pub batcher: Option<crate::engine::batch::Batcher>,

    /// Another engine took its place. What runs goes on, but the change feed
    /// is for one of them.
    pub retired: std::sync::atomic::AtomicBool,

    /// Tells the developer of what is probably a mistake.
    pub warnings: crate::engine::warnings::Warnings,
}

impl Shared {
    /// What a statement outside of transactions runs on.
    pub async fn executor(&self) -> Result<Box<dyn toasty::Executor>, crate::engine::Error> {
        crate::engine::callers::executor(&self.db, self.callers.as_ref()).await
    }

    /// A connection of the pool.
    pub async fn connection(&self) -> Result<Box<dyn toasty::Executor>, crate::engine::Error> {
        crate::engine::callers::connection(&self.db, self.callers.as_ref()).await
    }

    /// The caller whose reads must not be answered together with those of
    /// others.
    pub fn caller_apart(&self) -> Option<u64> {
        let callers = self.callers.as_ref().filter(|callers| callers.apart)?;
        (callers.current)()
    }

    pub fn is_custom_field(&self, model: ModelId, name: &str) -> bool {
        self.custom_fields.contains(&(model, name.to_owned()))
    }

    /// The actions whose application filters a read under `action` asks: a
    /// query with an action of its own is still a read.
    pub fn read_actions<'a>(&'a self, action: &'a str) -> Vec<&'a str> {
        if action == self.read_action { vec![action] } else { vec![action, &self.read_action] }
    }

    /// Whether application filters see the rows of a read under `action`.
    pub fn filters_reads(&self, model: ModelId, action: &str) -> bool {
        self.read_actions(action).iter().any(|action| self.abilities.has_app_filter(model, action))
    }
}
