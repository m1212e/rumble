//! Exchanges changes with the other instances through a [`PubSubBackend`].

use std::sync::{Arc, Weak};

use tokio::sync::mpsc;
use tracing::Instrument;

use super::{Change, Deliver, Forward, PubSubBackend, pack};
use crate::retry::Retry;
use crate::session::Inner;
use crate::{ErrorReport, Runtime, telemetry};

/// Sends this instance's changes to `on_change` and the backend. Changes made
/// while a publish is under way go out together next.
pub(crate) fn forward(
    backend: Arc<dyn PubSubBackend>,
    on_change: Option<Forward>,
    instance: String,
    runtime: &Runtime,
    report: Option<ErrorReport>,
) -> Forward {
    let (queue, mut changes) = mpsc::unbounded_channel::<String>();
    runtime.spawn(async move {
        while let Some(first) = changes.recv().await {
            backend.collect().await;

            let mut batch = vec![first];
            while let Ok(more) = changes.try_recv() {
                batch.push(more);
            }

            for message in pack(&instance, batch) {
                publish(&*backend, &instance, message, report.as_ref()).await;
            }
        }
    });

    Arc::new(move |change: &str| {
        if let Some(f) = &on_change {
            f(change);
        }

        let _ = queue.send(change.to_owned());
    })
}

async fn publish(backend: &dyn PubSubBackend, instance: &str, message: String, report: Option<&ErrorReport>) {
    let span = telemetry::span!(
        parent: None,
        "rumble.pubsub.publish",
        rumble.instance = instance,
        messaging.operation.type = "send",
        rumble.pubsub.changes = message.lines().count(),
    );

    if let Err(e) = backend.publish(message).instrument(span.clone()).await {
        telemetry::fail(&span, e.message());
        tracing::error!(parent: &span, error = %e, "pubsub publish failed");

        if let Some(report) = report {
            report(&e);
        }
    }
}

/// Delivers the changes other instances announce, until the engine is gone.
pub(crate) fn listen(backend: Arc<dyn PubSubBackend>, inner: &Arc<Inner>, report: Option<ErrorReport>) {
    let runtime = inner.runtime.clone();
    let retry = Retry::new("pubsub subscription", report);
    inner.runtime.spawn(listen_until_dropped(backend, Arc::downgrade(inner), runtime, retry));
}

async fn listen_until_dropped(backend: Arc<dyn PubSubBackend>, inner: Weak<Inner>, runtime: Runtime, mut retry: Retry) {
    let deliver = deliver(inner.clone());
    loop {
        let ended = match backend.subscribe(deliver.clone()).await {
            Ok(listening) => {
                if retry.succeeded() {
                    announce_all(&inner);
                }

                listening.await
            }
            Err(e) => Err(e),
        };

        let Err(e) = ended else { return };
        runtime.sleep(retry.failed(&e)).await;

        if inner.strong_count() == 0 {
            return;
        }
    }
}

/// After a failure the changes made meanwhile are unknown: announces one of
/// every model.
fn announce_all(inner: &Weak<Inner>) {
    if let Some(inner) = inner.upgrade() {
        inner.meta.models().for_each(|m| inner.pubsub.notify(Change::any(&m.name)));
    }
}

fn deliver(inner: Weak<Inner>) -> Deliver {
    Arc::new(move |message: &str| {
        let Some(inner) = inner.upgrade() else { return };
        match message.split_once(':') {
            // this instance's own changes were delivered already
            Some((from, changes)) if !from.is_empty() && from != inner.instance => {
                inner.pubsub.receive(&inner.instance, changes)
            }
            _ => {}
        }
    })
}
