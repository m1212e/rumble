//! Notices that tables changed.

use std::sync::Weak;

use tokio::sync::mpsc::UnboundedReceiver;

use crate::api::instance::Shared;
use crate::engine::pubsub::{Change, merge};

/// Looks at all tables from time to time, until the instance is gone.
pub(crate) async fn watch(live: Weak<Shared>) {
    while let Some(every) = live.upgrade().and_then(|live| live.runtime().ok()?.schema.every) {
        tokio::time::sleep(every).await;
        look(&live, None).await;
    }
}

/// Looks at the tables that other instances say have changed.
pub(super) async fn hear(live: Weak<Shared>, mut changes: UnboundedReceiver<Change>) {
    // some may have changed before it listened
    let mut next = Some(Change::runtime_tables(None));
    while let Some(change) = next {
        let waiting = std::iter::from_fn(|| changes.try_recv().ok());
        for Change { rows, .. } in merge(std::iter::once(change).chain(waiting)) {
            look(&live, rows.map(|(_, names)| names)).await;
        }

        next = changes.recv().await;
    }
}

async fn look(live: &Weak<Shared>, names: Option<Vec<String>>) {
    let Some(live) = live.upgrade() else { return };
    let Ok(runtime) = live.runtime() else { return };
    if let Err(e) = runtime.refresh(names.as_deref()).await {
        tracing::error!(error = %e, "the changed tables could not be read");
    }
}
