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

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_graphql::parser::types::OperationType;
use async_graphql::{Request, Response, Variables};
use futures_util::future::{AbortHandle, Abortable, Either, pending, select};
use futures_util::stream::BoxStream;
use futures_util::{FutureExt, StreamExt};
use serde_json::{Map, Value as Json, json};
use tracing::Instrument;

use crate::http::url::host;
use crate::http::{HttpRequest, HttpResponse};
use crate::rest::Incoming;
use crate::session::Refresh;
use crate::{BoxFuture, Ctx, Engine, Error, RestConfig, telemetry};

/// See [`WebhookConfig::max_active`].
pub const DEFAULT_MAX_ACTIVE: usize = 1000;

/// POSTs a JSON body to a URL.
pub type Deliver = Arc<dyn Fn(String, Json) -> BoxFuture<Result<(), Error>> + Send + Sync>;

/// What the last message says when a subscription stops.
#[derive(Clone)]
pub enum Termination {
    /// `{ reason }` with the reason it stopped.
    Reason,

    /// `{ reason }` with this text.
    Text(String),

    /// Built from the reason.
    Custom(Arc<dyn Fn(&str) -> Json + Send + Sync>),
}

/// Webhook delivery for subscriptions (see the module docs).
#[derive(Clone)]
pub struct WebhookConfig {
    /// Delivers an event. Fails on an answer other than 2xx.
    ///
    /// The URL comes from the caller: whoever may subscribe can make the
    /// server POST to any http(s) address. Refuse the ones that only this
    /// server should reach (`localhost`, private networks) here.
    pub deliver: Deliver,

    /// Stops a subscription after this long.
    pub max_lifetime: Option<Duration>,

    /// How many subscriptions may run at once, on this instance and for all
    /// callers together (default 1000). More are refused with 429.
    pub max_active: Option<usize>,

    pub termination: Option<Termination>,
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("max_lifetime", &self.max_lifetime)
            .field("max_active", &self.max_active)
            .field(
                "termination",
                &self.termination.as_ref().map(|t| match t {
                    Termination::Reason => "reason".to_string(),
                    Termination::Text(t) => t.clone(),
                    Termination::Custom(_) => "custom".to_string(),
                }),
            )
            .finish_non_exhaustive()
    }
}

impl WebhookConfig {
    /// Webhooks that deliver with `deliver`, which POSTs a JSON body to a URL
    /// and fails on an answer other than 2xx.
    pub fn new<F, Fut>(deliver: F) -> Self
    where
        F: Fn(String, Json) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), Error>> + Send + 'static,
    {
        Self {
            deliver: Arc::new(move |url, body| Box::pin(deliver(url, body))),
            max_lifetime: None,
            max_active: Some(DEFAULT_MAX_ACTIVE),
            termination: None,
        }
    }

    pub fn max_lifetime(mut self, lifetime: Duration) -> Self {
        self.max_lifetime = Some(lifetime);
        self
    }

    /// Lets at most `count` subscriptions run at once.
    pub fn max_active(mut self, count: usize) -> Self {
        self.max_active = Some(count);
        self
    }

    pub fn termination(mut self, termination: Termination) -> Self {
        self.termination = Some(termination);
        self
    }

    fn termination_message(&self, reason: &str) -> Option<Json> {
        let termination = match self.termination.as_ref()? {
            Termination::Reason => json!({ "reason": reason }),
            Termination::Text(t) => json!({ "reason": t }),
            Termination::Custom(f) => f(reason),
        };

        Some(json!({ "extensions": { "webhook": { "termination": termination } } }))
    }

    /// Sends the last message, if one is configured. A failure changes
    /// nothing: the subscription is gone either way.
    async fn announce_end(&self, url: String, reason: &str) {
        if let Some(message) = self.termination_message(reason) {
            let _ = (self.deliver)(url, message).await;
        }
    }
}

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

/// A subscription to start.
struct NewHook {
    url: String,
    field: String,
    generation: u64,
    variables: Map<String, Json>,
    ctx: Ctx,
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
            [id] if request.is("DELETE") => Ok(self.stop_hook(config, id).await),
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
        let mut body = json_object(request)?;
        let (Some(Json::String(field)), Some(Json::String(url))) = (body.remove("subscription"), body.remove("url"))
        else {
            return Err(HttpResponse::error(400, "send `subscription` and `url`"));
        };

        let web = url.starts_with("http://") || url.starts_with("https://");
        if !web || host(&url).is_empty() {
            return Err(HttpResponse::error(400, "`url` must be an http or https address"));
        }

        let variables = variables(&mut body)?;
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
        let variables = variables(&mut json_object(request)?)?;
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

    /// Stops a subscription; one that ended already is stopped, too.
    async fn stop_hook(&self, config: &WebhookConfig, id: &str) -> String {
        if let Some(hook) = self.webhooks.take(id, None) {
            hook.abort.abort();
            config.announce_end(hook.url, TERMINATED).await;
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
        let Some(route) = self.routes.iter().find(|r| r.kind == OperationType::Subscription && r.field == field) else {
            return Err(HttpResponse::error(404, format!("no subscription `{field}`")));
        };

        let query = route.operation(self.rest_view(rest), &variables);
        let request = Request::new(query).variables(Variables::from_json(Json::Object(variables)));
        let (abort, registration) = AbortHandle::new_pair();
        self.webhooks.add(id, Hook { url: url.clone(), field, generation, abort }, config.max_active)?;

        let events = self.execute_stream(self.session_refreshing(ctx, "webhook", context), request);

        let lifetime = match config.max_lifetime {
            Some(lifetime) => self.inner.runtime.sleep(lifetime),
            None => Box::pin(pending()),
        };

        let (hooks, config, id) = (self.webhooks.clone(), config.clone(), id.to_owned());
        let deliveries = Deliveries { deliver: config.deliver.clone(), instance: self.inner.instance.clone(), id, url };
        let task = async move {
            let reason = match select(Box::pin(deliveries.send(events)), lifetime).await {
                Either::Left((reason, _)) => reason,
                Either::Right(_) => LIFETIME,
            };

            if let Some(hook) = hooks.take(&deliveries.id, Some(generation)) {
                config.announce_end(hook.url, reason).await;
            }
        };

        self.inner.runtime.spawn(Abortable::new(task, registration).map(drop));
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

fn json_object(request: &HttpRequest) -> Result<Map<String, Json>, HttpResponse> {
    serde_json::from_slice(&request.body).map_err(|_| HttpResponse::error(400, "send a JSON object"))
}

fn variables(body: &mut Map<String, Json>) -> Result<Map<String, Json>, HttpResponse> {
    match body.remove("variables") {
        Some(Json::Object(variables)) => Ok(variables),
        None | Some(Json::Null) => Ok(Map::new()),
        Some(_) => Err(HttpResponse::error(400, "`variables` must be an object")),
    }
}
