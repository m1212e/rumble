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
    pub db: toasty::Db,
    pub callers: Option<crate::Callers>,
    pub meta: Arc<Meta>,
    pub abilities: Arc<Compiled>,
    pub default_limit: Option<i64>,
    pub read_action: String,

    /// Searchable columns per model.
    pub search: std::collections::HashMap<ModelId, Vec<usize>>,

    pub search_threshold: Option<f64>,
    pub search_ready: tokio::sync::OnceCell<Trigrams>,

    /// The fields the host wrote itself, by model. They take the place of a
    /// column or relation of the same name.
    pub custom_fields: HashSet<(ModelId, String)>,

    pub pubsub: crate::pubsub::PubSub,

    /// The models whose rows go or change with those of another.
    pub followers: tokio::sync::OnceCell<crate::foreign_keys::Followers>,

    pub telemetry: crate::telemetry::TelemetryConfig,
    pub limits: crate::graphql::Limits,

    /// This instance's id (see [`crate::Builder::instance`]).
    pub instance: String,

    /// Tells AI callers apart, besides requests over MCP.
    pub ai_detect: Option<crate::AiDetect>,

    pub runtime: crate::Runtime,

    /// The window collecting changes into one query subscription run.
    pub debounce: Option<std::time::Duration>,

    /// Idle connections for transactions rumble opens.
    pub tx_connections: crate::tx::Idle,

    /// Transactions rumble may have open at once.
    pub tx_slots: Arc<tokio::sync::Semaphore>,

    /// Writes run in a transaction (see [`crate::Builder::atomic_writes`]).
    pub atomic_writes: bool,

    /// Collects equal planned reads into one statement.
    pub batcher: crate::batch::Batcher,
}

/// The pg_trgm extension, for the fuzzy search.
#[derive(Debug)]
pub(crate) struct Trigrams {
    /// The schema it is in, which need not be on the search path.
    pub schema: Option<String>,

    /// The similarity a match needs, if not that of the database.
    pub threshold: Option<f64>,
}

impl Shared {
    /// What a statement outside of transactions runs on.
    pub async fn executor(&self) -> Result<Box<dyn toasty::Executor>, crate::Error> {
        crate::callers::executor(&self.db, self.callers.as_ref()).await
    }

    /// The caller whose reads must not be answered together with those of
    /// others.
    pub fn caller_apart(&self) -> Option<u64> {
        let callers = self.callers.as_ref().filter(|callers| callers.apart)?;
        (callers.current)()
    }

    /// What the fuzzy search needs, once there was one.
    pub fn trigrams(&self) -> Option<&Trigrams> {
        self.search_ready.get()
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
