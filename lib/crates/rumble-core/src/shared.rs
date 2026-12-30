//! What the [`Engine`](crate::Engine), its sessions and its background tasks
//! use together.

use std::collections::HashSet;
use std::sync::Arc;

use toasty_core::schema::app::ModelId;

use crate::abilities::Compiled;
use crate::meta::Meta;

/// Held once per engine: the pubsub, the transaction slots and the batcher
/// only work when every request has the same ones. Background tasks hold it
/// weakly, so they end with the engine.
pub(crate) struct Shared {
    /// The pool for statements outside of transactions, and the schema.
    pub db: toasty::Db,

    /// Tells the driver who each statement runs for, if it has to know.
    pub callers: Option<crate::Callers>,

    /// The models with their columns and relations, as the API names them.
    pub meta: Arc<Meta>,

    /// The rules and application filters by model and action.
    pub abilities: Arc<Compiled>,

    /// The action a read checks unless it names another.
    pub read_action: String,

    pub search: crate::loader::FuzzySearch,

    /// The fields the host wrote itself, by model. They take the place of a
    /// column or relation of the same name.
    pub custom_fields: HashSet<(ModelId, String)>,

    /// Delivers changes to the subscriptions here and forwards them to other
    /// instances.
    pub pubsub: crate::pubsub::PubSub,

    /// The models whose rows go or change with those of another.
    pub followers: tokio::sync::OnceCell<crate::foreign_keys::Followers>,

    /// What the spans of operations carry.
    pub telemetry: crate::telemetry::TelemetryConfig,

    /// What clients may ask for, and how long their queries may take.
    pub limits: crate::graphql::Limits,

    /// See [`crate::Builder::production_limits`].
    pub production_limits: Option<crate::graphql::Limits>,

    /// Whether the API shows how it is built (see [`crate::graphql::SchemaConfig::api_docs`]).
    pub api_docs: bool,

    /// See [`crate::Builder::read_database_error`].
    pub read_database_error: crate::ReadDatabaseError,

    /// This instance's id (see [`crate::Builder::instance`]).
    pub instance: String,

    /// Tells AI callers apart, besides requests over MCP.
    pub ai_detect: Option<crate::AiDetect>,

    /// Runs background tasks and timers.
    pub runtime: crate::Runtime,

    /// The window collecting changes into one query subscription run.
    pub debounce: Option<std::time::Duration>,

    pub transactions: crate::tx::Transactions,

    /// Runs reads that end after the query timeout; `None` without one, or
    /// without a connection to end them from.
    pub overdue: Option<crate::overdue::Overdue>,

    /// Collects equal planned reads into one statement.
    pub batcher: Option<crate::batch::Batcher>,

    /// Tells the developer of what is probably a mistake.
    pub warnings: crate::warnings::Warnings,
}

impl Shared {
    /// What a statement outside of transactions runs on.
    pub async fn executor(&self) -> Result<Box<dyn toasty::Executor>, crate::Error> {
        crate::callers::executor(&self.db, self.callers.as_ref()).await
    }

    /// A connection of the pool.
    pub async fn connection(&self) -> Result<Box<dyn toasty::Executor>, crate::Error> {
        crate::callers::connection(&self.db, self.callers.as_ref()).await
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
