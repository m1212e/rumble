//! Exchanges changes with the other instances through a [`PubSubBackend`].

use std::sync::{Arc, Weak};

use futures_util::future::{Either, select};
use tokio::sync::mpsc;
use tracing::Instrument;

use super::change::sender;
use super::{Change, Deliver, Forward, PubSubBackend, pack, unpack};
use crate::engine::retry::Retry;
use crate::engine::shared::Shared;
use crate::engine::{Error, ErrorReport, Runtime, telemetry};

/// Sends this instance's changes to `on_change` and the backend. Changes made
/// while a publish is under way go out together next. After a failed one, any
/// row of its models counts as changed, and that is sent until it arrives.
pub(crate) fn forward(
    backend: Arc<dyn PubSubBackend>,
    on_change: Option<Forward>,
    instance: String,
    runtime: &Runtime,
    report: Option<ErrorReport>,
) -> Forward {
    let (queue, mut changes) = mpsc::unbounded_channel::<String>();
    let timer = runtime.clone();
    runtime.spawn(async move {
        let mut retry = Retry::new("pubsub publish", report);
        let mut missed: Vec<String> = Vec::new();
        let mut wait = None;

        loop {
            let first = match wait.take() {
                None => changes.recv().await,
                Some(wait) => match select(Box::pin(changes.recv()), timer.sleep(wait)).await {
                    Either::Left((change, _)) => change,
                    Either::Right(_) => missed.pop(),
                },
            };

            let Some(first) = first else { return };
            backend.collect().await;

            let mut batch = std::mem::take(&mut missed);
            batch.push(first);
            while let Ok(more) = changes.try_recv() {
                batch.push(more);
            }

            for message in pack(&instance, batch) {
                match publish(&*backend, &instance, &message).await {
                    Ok(()) => {}
                    Err(e) => {
                        wait = Some(retry.failed(&e));
                        missed.extend(models_of(&message));
                    }
                }
            }

            if missed.is_empty() {
                retry.succeeded();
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

/// What to announce in place of a `message` that was lost: any row of its models
/// changed. Stopped webhooks stay as they are.
fn models_of(message: &str) -> impl Iterator<Item = String> + '_ {
    let changes = message.split_once(':').map_or("", |(_, changes)| changes);
    unpack(changes).map(|change| match change.stopped_webhooks() {
        Some(_) => change.encode(),
        None => Change::any(change.model).encode(),
    })
}

async fn publish(backend: &dyn PubSubBackend, instance: &str, message: &str) -> Result<(), Error> {
    let span = telemetry::span!(
        parent: None,
        "rumble.pubsub.publish",
        rumble.instance = instance,
        messaging.operation.type = "send",
        rumble.pubsub.changes = message.lines().count(),
    );

    let published = backend.publish(message.to_owned()).instrument(span.clone()).await;
    published.inspect_err(|e| telemetry::fail(&span, e.message()))
}

/// Delivers the changes other instances announce, until the engine is gone.
pub(crate) fn listen(backend: Arc<dyn PubSubBackend>, shared: &Arc<Shared>, report: Option<ErrorReport>) {
    let runtime = shared.runtime.clone();
    let retry = Retry::new("pubsub subscription", report);
    shared.runtime.spawn(listen_until_dropped(backend, Arc::downgrade(shared), runtime, retry));
}

async fn listen_until_dropped(
    backend: Arc<dyn PubSubBackend>,
    shared: Weak<Shared>,
    runtime: Runtime,
    mut retry: Retry,
) {
    let deliver = deliver(shared.clone());
    loop {
        let ended = match backend.subscribe(deliver.clone()).await {
            Ok(listening) => {
                if retry.succeeded() {
                    announce_all(&shared);
                }

                listening.await
            }
            Err(e) => Err(e),
        };

        let Err(e) = ended else { return };
        runtime.sleep(retry.failed(&e)).await;

        if shared.strong_count() == 0 {
            return;
        }
    }
}

/// After a failure the changes made meanwhile are unknown: announces one of
/// every model.
fn announce_all(shared: &Weak<Shared>) {
    if let Some(shared) = shared.upgrade() {
        shared.meta.models().for_each(|m| shared.pubsub.notify(Change::any(&m.name)));
    }
}

fn deliver(shared: Weak<Shared>) -> Deliver {
    Arc::new(move |message: &str| {
        let Some(shared) = shared.upgrade() else { return };
        match message.split_once(':') {
            // this instance's own changes were delivered already
            Some((from, changes)) if !from.is_empty() && from != sender(&shared.instance) => {
                shared.pubsub.receive(&shared.instance, changes)
            }
            _ => {}
        }
    })
}
