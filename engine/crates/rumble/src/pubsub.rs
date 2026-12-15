//! Change notifications for subscriptions and live queries.
//!
//! The engine announces every write it makes as a change of the written
//! table. Subscriptions re-run when a table they read changes. Writes made
//! outside the engine are announced with [`crate::Rumble::changed`]. To share
//! changes between several server instances, a host forwards announcements
//! (see [`crate::Builder::on_change`]) to a broker such as Redis or Postgres
//! `NOTIFY`, and passes the ones it receives to [`crate::Rumble::notify`].

use std::sync::Arc;

use tokio::sync::broadcast;

pub type Forward = Arc<dyn Fn(&str) + Send + Sync>;

pub(crate) struct PubSub {
    local: broadcast::Sender<Arc<str>>,
    forward: Option<Forward>,
}

impl PubSub {
    pub fn new(forward: Option<Forward>) -> Self {
        let (local, _) = broadcast::channel(1024);
        Self { local, forward }
    }

    /// A change made by this instance: delivered here and forwarded.
    pub fn publish(&self, table: &str) {
        self.notify(table);
        if let Some(forward) = &self.forward {
            forward(table);
        }
    }

    /// A change, wherever it was made: delivered to this instance only.
    pub fn notify(&self, table: &str) {
        let _ = self.local.send(Arc::from(table));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<str>> {
        self.local.subscribe()
    }
}
