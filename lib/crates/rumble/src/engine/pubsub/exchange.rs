//! Exchanges changes with the other instances through a [`PubSubBackend`].

use std::sync::{Arc, Weak};

use futures_util::future::{Either, select};
use tokio::sync::mpsc;
use tracing::Instrument;

use super::change::sender;
use super::{Change, Deliver, Forward, PubSub, PubSubBackend, pack, unpack};
use crate::engine::retry::Retry;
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

/// Delivers the changes other instances announce, until no engine uses `pubsub`.
pub(crate) fn listen(
    backend: Arc<dyn PubSubBackend>,
    pubsub: &Arc<PubSub>,
    instance: &str,
    runtime: &Runtime,
    report: Option<ErrorReport>,
) {
    let retry = Retry::new("pubsub subscription", report);
    let listening = listen_until_dropped(backend, Arc::downgrade(pubsub), instance.to_owned(), runtime.clone(), retry);
    runtime.spawn(listening);
}

async fn listen_until_dropped(
    backend: Arc<dyn PubSubBackend>,
    pubsub: Weak<PubSub>,
    instance: String,
    runtime: Runtime,
    mut retry: Retry,
) {
    let deliver = deliver(pubsub.clone(), instance);
    loop {
        let ended = match backend.subscribe(deliver.clone()).await {
            Ok(listening) => {
                // the changes made since the failure are unknown
                if retry.succeeded()
                    && let Some(pubsub) = pubsub.upgrade()
                {
                    pubsub.notify_all();
                }

                listening.await
            }
            Err(e) => Err(e),
        };

        let Err(e) = ended else { return };
        runtime.sleep(retry.failed(&e)).await;

        if pubsub.strong_count() == 0 {
            return;
        }
    }
}

fn deliver(pubsub: Weak<PubSub>, instance: String) -> Deliver {
    Arc::new(move |message: &str| {
        let Some(pubsub) = pubsub.upgrade() else { return };
        match message.split_once(':') {
            // this instance's own changes were delivered already
            Some((from, changes)) if !from.is_empty() && from != sender(&instance) => {
                pubsub.receive(&instance, changes)
            }
            _ => {}
        }
    })
}
