//! Subscriptions delivered to webhooks, as SOFA does:
//!
//! - `POST {base}/webhook` with `{ subscription, variables, url }` starts
//!   the subscription and answers `{ id }`. Every event is POSTed to `url`
//!   as a GraphQL result (`{ data: { field: ... } }`).
//! - `POST {base}/webhook/{id}` with `{ variables }` restarts it with new
//!   variables (and the context of this request).
//! - `DELETE {base}/webhook/{id}` stops it.
//!
//! The context is built again before each result, from the request that started
//! the subscription: a caller who lost their rights gets the error as the last
//! event. A failed delivery stops the subscription, too. With a termination message
//! configured, a last `{ extensions: { webhook: { termination } } }` is sent
//! when the subscription stops, with the reason.

mod config;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_graphql::Response;
use async_graphql::parser::types::OperationType;
use futures_util::future::{AbortHandle, Abortable, Either, pending, select};
use futures_util::stream::BoxStream;
use futures_util::{FutureExt, StreamExt};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use tracing::Instrument;

use crate::http::HttpResponse;
use crate::http::url::host;
use crate::rest::Incoming;
use crate::session::{Refresh, Transport};
use crate::{Ctx, Engine, RestConfig, telemetry};

pub use self::config::{DEFAULT_MAX_ACTIVE, Deliver, Termination, WebhookConfig};

struct Hook {
    url: String,
    field: String,

    /// Bumped on every restart, so a finished old task leaves the new one be.
    generation: u64,

    abort: AbortHandle,
}

#[derive(Clone, Default)]
pub(crate) struct Hooks(Arc<Mutex<HashMap<String, Hook>>>);

impl Hooks {
    /// Adds a subscription, unless `max` run already.
    fn add(&self, id: &str, hook: Hook, max: Option<usize>) -> Result<(), HttpResponse> {
        let mut map = self.0.lock().unwrap();
        if max.is_some_and(|max| map.len() >= max) {
            return Err(HttpResponse::error(429, "too many webhook subscriptions are running"));
        }

        map.insert(id.to_owned(), hook);
        Ok(())
    }

    fn take(&self, id: &str, generation: Option<u64>) -> Option<Hook> {
        let mut map = self.0.lock().unwrap();
        match map.get(id) {
            Some(h) if generation.is_none_or(|g| g == h.generation) => map.remove(id),
            _ => None,
        }
    }
}

const TERMINATED: &str = "Subscription terminated";
const COMPLETED: &str = "Subscription completed gracefully";
const FAILED: &str = "Subscription ended with an error";
const DELIVERY: &str = "Subscription stopped due to delivery error";
const LIFETIME: &str = "Max subscription lifetime reached";

/// The body starting a subscription.
#[derive(Deserialize)]
#[serde(expecting = "a JSON object")]
struct Create {
    subscription: String,
    url: String,
    variables: Option<Map<String, Json>>,
}

/// The body restarting one.
#[derive(Deserialize)]
#[serde(expecting = "a JSON object")]
struct Restart {
    variables: Option<Map<String, Json>>,
}

/// A subscription to start.
struct NewHook {
    url: String,
    field: String,
    generation: u64,
    variables: Map<String, Json>,
    ctx: Ctx,

    /// Builds `ctx` again before each later result.
    context: Refresh,
}

impl Engine {
    /// Answers a request to the webhook routes with the subscription's id.
    pub(crate) async fn webhook(
        &self,
        rest: &RestConfig,
        config: &WebhookConfig,
        segments: &[String],
        incoming: Incoming<'_>,
    ) -> HttpResponse {
        let request = incoming.request;
        let answered = match segments {
            [] if request.is("POST") => self.create_hook(rest, config, incoming).await,
            [id] if request.is("POST") => self.restart_hook(rest, config, id, incoming).await,
            [id] if request.is("DELETE") => Ok(self.stop_hook(config, id)),
            _ if request.is("POST") || request.is("DELETE") => Err(HttpResponse::error(404, "no such route")),
            _ => Err(HttpResponse::method_not_allowed("use POST or DELETE", "POST, DELETE")),
        };

        match answered {
            Ok(id) => HttpResponse::json(200, &json!({ "id": id })),
            Err(refused) => refused,
        }
    }

    async fn create_hook(
        &self,
        rest: &RestConfig,
        config: &WebhookConfig,
        incoming: Incoming<'_>,
    ) -> Result<String, HttpResponse> {
        let Incoming { request, context } = incoming;
        let Create { subscription: field, url, variables } = request.json()?;
        let web = url.starts_with("http://") || url.starts_with("https://");
        if !web || host(&url).is_empty() {
            return Err(HttpResponse::error(400, "`url` must be an http or https address"));
        }

        let variables = variables.unwrap_or_default();
        let ctx = context().await.map_err(|e| self.context_failed(&e))?;
        let id = crate::random_id();
        self.start_hook(rest, config, &id, NewHook { url, field, generation: 0, variables, ctx, context })?;
        Ok(id)
    }

    async fn restart_hook(
        &self,
        rest: &RestConfig,
        config: &WebhookConfig,
        id: &str,
        incoming: Incoming<'_>,
    ) -> Result<String, HttpResponse> {
        let Incoming { request, context } = incoming;
        let variables = request.json::<Restart>()?.variables.unwrap_or_default();
        let ctx = context().await.map_err(|e| self.context_failed(&e))?;
        let Some(old) = self.webhooks.take(id, None) else {
            return Err(HttpResponse::error(404, format!("no subscription `{id}`")));
        };

        old.abort.abort();

        let generation = old.generation + 1;
        let hook = NewHook { url: old.url, field: old.field, generation, variables, ctx, context };
        self.start_hook(rest, config, id, hook)?;
        Ok(id.to_owned())
    }

    /// Stops a subscription; one that ended already is stopped, too. The answer
    /// doesn't wait for the target to take the last message.
    fn stop_hook(&self, config: &WebhookConfig, id: &str) -> String {
        if let Some(hook) = self.webhooks.take(id, None) {
            hook.abort.abort();
            let config = config.clone();
            self.shared.runtime.spawn(async move { config.announce_end(hook.url, TERMINATED).await });
        }

        id.to_owned()
    }

    fn start_hook(
        &self,
        rest: &RestConfig,
        config: &WebhookConfig,
        id: &str,
        hook: NewHook,
    ) -> Result<(), HttpResponse> {
        let NewHook { url, field, generation, variables, ctx, context } = hook;
        let Some(route) = self.api.routes.iter().find(|r| r.kind == OperationType::Subscription && r.field == field)
        else {
            return Err(HttpResponse::error(404, format!("no subscription `{field}`")));
        };

        let request = route.request(route.kind, self.rest_view(rest), variables);
        let (abort, registration) = AbortHandle::new_pair();
        self.webhooks.add(id, Hook { url: url.clone(), field, generation, abort }, config.max_active)?;

        let events = self.execute_stream(self.session_refreshing(ctx, Transport::Webhook, context), request);

        let lifetime = match config.max_lifetime {
            Some(lifetime) => self.shared.runtime.sleep(lifetime),
            None => Box::pin(pending()),
        };

        let (hooks, config, id) = (self.webhooks.clone(), config.clone(), id.to_owned());
        let deliveries =
            Deliveries { deliver: config.deliver.clone(), instance: self.shared.instance.clone(), id, url };
        let task = async move {
            let reason = match select(Box::pin(deliveries.send(events)), lifetime).await {
                Either::Left((reason, _)) => reason,
                Either::Right(_) => LIFETIME,
            };

            if let Some(hook) = hooks.take(&deliveries.id, Some(generation)) {
                config.announce_end(hook.url, reason).await;
            }
        };

        self.shared.runtime.spawn(Abortable::new(task, registration).map(drop));
        Ok(())
    }
}

/// Where the events of one subscription go.
struct Deliveries {
    deliver: Deliver,
    instance: String,
    id: String,
    url: String,
}

impl Deliveries {
    /// Sends every event; the reason the subscription stopped.
    async fn send(&self, mut events: BoxStream<'static, Response>) -> &'static str {
        let mut failed = false;
        while let Some(event) = events.next().await {
            failed = event.is_err();
            let body = serde_json::to_value(&event).unwrap_or(Json::Null);
            let span = telemetry::span!(
                parent: None,
                "rumble.webhook.deliver",
                rumble.instance = self.instance.as_str(),
                rumble.webhook.id = self.id.as_str(),
                server.address = host(&self.url),
            );

            if let Err(e) = (self.deliver)(self.url.clone(), body).instrument(span.clone()).await {
                telemetry::fail(&span, e.message());
                return DELIVERY;
            }
        }

        if failed { FAILED } else { COMPLETED }
    }
}
