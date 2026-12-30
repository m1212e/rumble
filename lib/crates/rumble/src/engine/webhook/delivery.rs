//! Sends the messages of one subscription, again when that fails.

use async_graphql::Response;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use tracing::Instrument;

use super::WebhookConfig;
use super::message::{Action, End, Kind, Message};
use super::queue::{Full, Keep, Queue};
use super::signing::{Challenge, Secret};
use crate::engine::http::url::host;
use crate::engine::{Error, Runtime, telemetry};

/// Where the messages of a subscription go.
pub(super) struct Target {
    pub config: WebhookConfig,
    pub runtime: Runtime,

    /// The id of this instance, for traces.
    pub instance: String,

    /// The subscription's id. Whoever knows it can stop the subscription, so it
    /// is not in traces.
    pub id: String,

    pub url: String,
    pub secret: Secret,

    /// See [`super::Create::verifier`].
    pub verifier: Option<String>,
}

/// Why a message did not arrive.
enum Failed {
    /// The target wants no more messages.
    Unwanted,

    /// It may work later.
    Now(Error),
}

/// `410 Gone` says so in Standard Webhooks, `404 Not Found` in Apollo's protocol.
const UNWANTED: [u16; 2] = [404, 410];

impl Target {
    /// Asks the target to show that it knows the secret, as Standard Webhooks'
    /// endpoint verification says.
    pub(super) async fn verify(&self) -> Result<(), Error> {
        let (body, challenge) = (self.body(Action::Check)?, Challenge::random());
        let mut headers = self.secret.sign(&crate::engine::random_id(), &body)?;
        challenge.ask(&mut headers)?;

        let answer = (self.config.deliver)(self.url.clone(), body, headers).await;
        let is_met = |a: &http::Response<()>| a.status().is_success() && challenge.is_met(&self.secret, a.headers());
        if answer.is_ok_and(|answer| is_met(&answer)) {
            return Ok(());
        }

        Err(Error::new("the target of `url` did not answer the `webhook-challenge` with its `secret`"))
    }

    /// Delivers the results of a subscription until it ends; why it did.
    pub(super) async fn deliver(&self, mut events: BoxStream<'static, Response>, keep: Keep) -> End {
        let queue = Queue::new(keep);
        let read = async {
            let mut end = End::Completed;
            while let Some(event) = events.next().await {
                end = if event.is_err() { End::Failed } else { End::Completed };
                if let Err(Full) = queue.push(Action::Next { payload: Box::new(event) }) {
                    return End::TooManyEvents;
                }
            }

            end
        };

        let mut send = std::pin::pin!(async {
            while let Some(result) = queue.next().await {
                self.send(result, true).await?;
            }

            Ok(())
        });

        let end = tokio::select! {
            sent = &mut send => return sent.err().unwrap_or(End::Completed),
            end = read => end,
        };

        if end == End::TooManyEvents {
            return end;
        }

        queue.finish();
        send.await.err().unwrap_or(end)
    }

    /// Tells the target that the subscription ended.
    pub(super) async fn complete(&self, end: End) {
        if let Some(last) = end.message() {
            // a target that takes nothing is not waited for, nor is one at a shutdown;
            // the subscription is over either way
            let _ = self.send(last, !matches!(end, End::Undeliverable | End::Shutdown)).await;
        }
    }

    /// Sends a message, with all its tries if `again`. Every try has the same
    /// `webhook-id`, so that a target knows a message it got twice.
    async fn send(&self, action: Action, again: bool) -> Result<(), End> {
        let (body, id) = (self.body(action).map_err(|_| End::Undeliverable)?, crate::engine::random_id());
        let mut waits = self.config.retry_waits.iter().filter(|_| again);
        loop {
            match self.attempt(&id, &body).await {
                Ok(()) => return Ok(()),
                Err(Failed::Unwanted) => return Err(End::Unwanted),
                Err(Failed::Now(_)) => {}
            }

            let wait = waits.next().ok_or(End::Undeliverable)?;
            self.runtime.sleep(*wait).await;
        }
    }

    async fn attempt(&self, id: &str, body: &str) -> Result<(), Failed> {
        let span = telemetry::span!(
            parent: None,
            "rumble.webhook.deliver",
            rumble.instance = self.instance.as_str(),
            server.address = host(&self.url),
        );

        let sent = self.post(id, body).instrument(span.clone()).await;
        sent.inspect_err(|failed| match failed {
            Failed::Unwanted => telemetry::fail(&span, "the target wants no more messages"),
            Failed::Now(e) => telemetry::fail(&span, e.message()),
        })
    }

    async fn post(&self, id: &str, body: &str) -> Result<(), Failed> {
        self.config.check_target(&self.url).await.map_err(Failed::Now)?;
        let headers = self.secret.sign(id, body).map_err(Failed::Now)?;
        let answer = (self.config.deliver)(self.url.clone(), body.to_owned(), headers).await.map_err(Failed::Now)?;
        match answer.status() {
            status if status.is_success() => Ok(()),
            status if UNWANTED.contains(&status.as_u16()) => Err(Failed::Unwanted),
            status => Err(Failed::Now(Error::new(format!("the target answered {status}")))),
        }
    }

    fn body(&self, action: Action) -> Result<String, Error> {
        let message = Message { kind: Kind::Subscription, action, id: &self.id, verifier: self.verifier.as_deref() };
        serde_json::to_string(&message).map_err(|e| Error::internal(e.to_string()))
    }
}
