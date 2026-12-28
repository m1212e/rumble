//! What the [`Engine`](crate::Engine), its sessions and its background tasks
//! use together.

use std::sync::Arc;

use toasty_core::schema::app::ModelId;

use crate::abilities::Compiled;
use crate::meta::Meta;

/// Held once per engine: the pubsub, the transaction slots and the batcher
/// only work when every request has the same ones. Background tasks hold it
/// weakly, so they end with the engine.
pub(crate) struct Shared {
    pub db: toasty::Db,
    pub meta: Arc<Meta>,
    pub abilities: Arc<Compiled>,
    pub default_limit: Option<i64>,
    pub read_action: String,

    /// Searchable columns per model.
    pub search: std::collections::HashMap<ModelId, Vec<usize>>,

    pub search_threshold: Option<f64>,
    pub search_ready: tokio::sync::OnceCell<()>,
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
