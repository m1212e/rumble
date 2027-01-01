//! Change notifications for subscriptions and query subscriptions.
//!
//! The engine announces every write it makes as a change of the written
//! model, with the primary keys of the written rows. A query subscription runs
//! again when a change concerns a row it holds; an insert, or an update of
//! a row it does not hold, re-runs it only if the row can enter it (see
//! `graphql::subscription`). A change without keys re-runs every query subscription that
//! reads the model. Writes made outside the engine are announced with
//! [`crate::engine::Engine::changed`] and [`crate::engine::Engine::changed_rows`]. To share
//! changes between several server instances, a host forwards announcements
//! (see [`crate::engine::Builder::on_change`]) to a broker such as Redis or Postgres
//! `NOTIFY`, and passes the ones it receives to [`crate::engine::Engine::notify`].

mod change;
pub(crate) mod exchange;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tokio::sync::{broadcast, mpsc};

pub(crate) use change::merge;
pub use change::{Change, ChangeKind, key_text, pack, unpack};

use crate::engine::Error;
use crate::engine::webhook::Hooks;

pub type Forward = Arc<dyn Fn(&str) + Send + Sync>;

pub(crate) struct PubSub {
    /// Hands changes to the subscriptions of this instance.
    local: broadcast::Sender<Arc<Change>>,

    /// Sends changes to the other instances.
    forward: Option<Forward>,

    /// How many changes were announced.
    known: AtomicU64,

    /// The webhook subscriptions of this instance, which others may stop.
    pub webhooks: Hooks,

    /// The names of the models of every engine that used it: an instance whose
    /// tables change while it runs has one engine after the other, and the
    /// subscriptions of the earlier ones go on.
    models: Mutex<HashSet<String>>,

    /// Gets the tables made at runtime that other instances changed.
    runtime_tables: OnceLock<mpsc::UnboundedSender<Change>>,
}

impl PubSub {
    pub fn new(forward: Option<Forward>) -> Self {
        let (local, _) = broadcast::channel(1024);

        Self {
            local,
            forward,
            known: AtomicU64::new(0),
            webhooks: Hooks::default(),
            models: Mutex::default(),
            runtime_tables: OnceLock::new(),
        }
    }

    /// Tells it the models of an engine that uses it.
    pub fn add_models<'a>(&self, names: impl Iterator<Item = &'a str>) {
        self.models.lock().unwrap().extend(names.map(str::to_owned));
    }

    /// The tables made at runtime that other instances change from now on; `None`
    /// without others.
    #[cfg(feature = "runtime-schema")]
    pub fn runtime_tables(&self) -> Option<mpsc::UnboundedReceiver<Change>> {
        self.forward.as_ref()?;
        let (changed, changes) = mpsc::unbounded_channel();
        self.runtime_tables.set(changed).ok()?;
        Some(changes)
    }

    /// Tells only the other instances of a change.
    #[cfg(feature = "runtime-schema")]
    pub fn tell_others(&self, change: &Change) {
        if let Some(forward) = &self.forward {
            forward(&change.encode());
        }
    }

    /// A change of any row of any model, for when changes may have been missed.
    pub fn notify_all(&self) {
        let models = self.models.lock().unwrap().clone();
        models.into_iter().for_each(|model| self.notify(Change::any(model)));
        self.notify(Change::runtime_tables(None));
    }

    /// A change made by this instance: delivered here and forwarded.
    pub fn publish(&self, change: Change) {
        if let Some(forward) = &self.forward {
            forward(&change.encode());
        }

        self.notify(change);
    }

    /// A change, wherever it was made: delivered to this instance only.
    pub fn notify(&self, change: Change) {
        if let Some(stopped) = change.stopped_webhooks() {
            for id in stopped {
                self.webhooks.stop(id);
            }

            return;
        }

        if change.is_of_runtime_tables() {
            // most instances have none
            let _ = self.runtime_tables.get().map(|changed| changed.send(change));
            return;
        }

        // first: who hears of the change and reads knows of it
        self.known.fetch_add(1, Ordering::SeqCst);
        let _ = self.local.send(Arc::new(change));
    }

    /// Grows with every change announced here and every run. What is read after this
    /// contains the changes counted, as they are announced once written.
    pub fn next_run(&self) -> u64 {
        self.known.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Whether anyone would hear of a change, here or on another instance.
    pub fn has_listeners(&self) -> bool {
        self.forward.is_some() || self.local.receiver_count() > 0
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Change>> {
        self.local.subscribe()
    }

    /// Passes on the changes of a message from another instance (the part
    /// after `<instance>:`), under a `rumble.pubsub.receive` span.
    pub(crate) fn receive(&self, instance: &str, changes: &str) {
        let changes: Vec<_> = unpack(changes).collect();
        let _span = crate::engine::telemetry::span!(
            parent: None,
            "rumble.pubsub.receive",
            rumble.instance = instance,
            messaging.operation.type = "receive",
            rumble.pubsub.changes = changes.len(),
        )
        .entered();

        changes.into_iter().for_each(|change| self.notify(change));
    }
}

/// Receives one message of the backend.
pub type Deliver = Arc<dyn Fn(&str) + Send + Sync>;

/// Carries change announcements between server instances. rumble publishes
/// `"<instance>:<change>"` for each of its changes (see [`Change::encode`]),
/// with the model's table for its name, and ignores its own when they come back. Every host speaks the same
/// format, so Rust and TypeScript servers can share a broker.
#[async_trait::async_trait]
pub trait PubSubBackend: Send + Sync + 'static {
    async fn publish(&self, message: String) -> Result<(), Error>;

    /// Runs after a change and before its message is packed: the changes made
    /// until it returns join that message. Returns at once by default.
    async fn collect(&self) {}

    /// Starts to deliver the messages of every instance. Returns once it
    /// listens, with a future that ends when it stops listening.
    ///
    /// rumble subscribes again after an error, here or from the future, and
    /// then runs the query subscriptions again, as they may have missed changes.
    async fn subscribe(&self, deliver: Deliver) -> Result<Listening, Error>;
}

/// Ends with an error when the connection is lost, or with `Ok` when it was
/// closed on purpose. Never ends if the backend reconnects by itself.
pub type Listening = futures_util::future::BoxFuture<'static, Result<(), Error>>;

/// The channel the built-in backends use unless told otherwise.
pub const DEFAULT_CHANNEL: &str = "rumble_changes";
