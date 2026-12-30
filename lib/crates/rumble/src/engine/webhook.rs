//! Subscriptions delivered to webhooks:
//!
//! - `POST {base}/webhook` with `{ subscription, variables, url }` starts the
//!   subscription and answers `{ id, secret }`.
//! - `DELETE {base}/webhook/{id}` stops it, whichever instance runs it.
//!
//! The messages to `url` are those of Apollo's callback protocol: `next` with
//! each result and `complete` at the end. They are signed as Standard Webhooks
//! says, with the secret, and tried again when they fail.
//!
//! The context is built again before each result, from the request that started
//! the subscription: a caller who lost their rights gets the error as the last
//! result. Subscriptions live in the memory of the instance that started them.

mod config;
mod delivery;
mod message;
mod queue;
mod running;
mod signing;
mod target;

use async_graphql::parser::types::OperationType;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};

pub use self::config::{DEFAULT_MAX_ACTIVE, Deliver, WebhookConfig};
use self::delivery::Target;
pub(crate) use self::message::End;
use self::queue::Keep;
pub(crate) use self::running::Hooks;
use self::signing::Secret;
pub use self::target::Resolve;
use crate::engine::http::HttpResponse;
use crate::engine::pubsub::Change;
use crate::engine::rest::Incoming;
use crate::engine::session::Transport;
use crate::engine::{Engine, RestConfig};

/// The body starting a subscription.
#[derive(Deserialize)]
#[serde(expecting = "a JSON object")]
struct Create {
    subscription: String,
    url: String,
    variables: Option<Map<String, Json>>,

    /// Signs the messages, instead of a new one.
    secret: Option<String>,

    /// Sent back with every message, for the target to know them by.
    verifier: Option<String>,
}

impl Engine {
    /// Answers a request to the webhook routes.
    pub(crate) async fn webhook(
        &self,
        rest: &RestConfig,
        config: &WebhookConfig,
        segments: &[String],
        incoming: Incoming<'_>,
    ) -> HttpResponse {
        let request = incoming.request;
        match segments {
            [] if request.is("POST") => {
                self.create_hook(rest, config, incoming).await.unwrap_or_else(|refused| refused)
            }
            [id] if request.is("DELETE") => {
                self.stop_hook(id);
                HttpResponse::json(200, &json!({ "id": id }))
            }
            [] => HttpResponse::method_not_allowed("use POST", "POST"),
            [_] => HttpResponse::method_not_allowed("use DELETE", "DELETE"),
            _ => HttpResponse::error(404, "no such route"),
        }
    }

    async fn create_hook(
        &self,
        rest: &RestConfig,
        config: &WebhookConfig,
        incoming: Incoming<'_>,
    ) -> Result<HttpResponse, HttpResponse> {
        let refused = |e: crate::engine::Error| HttpResponse::error(400, e.message());
        let Incoming { request, context } = incoming;
        let Create { subscription: field, url, variables, secret, verifier } = request.json()?;
        if config.verify_targets && secret.is_none() {
            return Err(HttpResponse::error(400, "`secret` is missing: the target has to know it already"));
        }

        let secret = secret.map_or_else(|| Ok(Secret::random()), Secret::given).map_err(refused)?;
        let secret_text = secret.text().to_owned();
        config.check_target(&url).await.map_err(refused)?;

        let ctx = context().await.map_err(|e| self.context_failed(&e))?;
        let Some(route) = self.api.routes.iter().find(|r| r.kind == OperationType::Subscription && r.field == field)
        else {
            return Err(HttpResponse::error(404, format!("no subscription `{field}`")));
        };

        let id = crate::engine::random_id();
        let instance = self.shared.instance.clone();
        let (config, runtime) = (config.clone(), self.shared.runtime.clone());
        let target = Target { config, runtime, instance, id: id.clone(), url, secret, verifier };
        if target.config.verify_targets {
            target.verify().await.map_err(refused)?;
        }

        let request = route.request(route.kind, self.rest_view(rest), variables.unwrap_or_default());
        let session = self.session_refreshing(ctx, Transport::Webhook, context);
        let keep = if self.subscriptions.own_fields.contains(&field) { Keep::All } else { Keep::Newest };
        self.shared.pubsub.webhooks.start(target, || self.execute_stream(session, request), keep)?;
        Ok(HttpResponse::json(200, &json!({ "id": id, "secret": secret_text })))
    }

    /// Stops a subscription, here or on another instance; one that ended already
    /// is stopped, too. The answer doesn't wait for the last message.
    fn stop_hook(&self, id: &str) {
        let pubsub = &self.shared.pubsub;
        if !pubsub.webhooks.stop(id) && crate::engine::id::is_id(id) {
            pubsub.publish(Change::stopped_webhook(id));
        }
    }

    /// Ends the webhook subscriptions of this instance and waits for a few
    /// seconds until their targets know. For an orderly shutdown.
    pub async fn close(&self) {
        self.shared.pubsub.webhooks.close(&self.shared.runtime).await;
    }
}
