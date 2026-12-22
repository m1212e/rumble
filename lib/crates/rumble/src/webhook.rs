//! Subscriptions delivered to webhooks, as SOFA does:
//!
//! - `POST {base}/webhook` with `{ subscription, variables, url }` starts
//!   the subscription and answers `{ id }`. Every event is POSTed to `url`
//!   as a GraphQL result (`{ data: { field: ... } }`).
//! - `POST {base}/webhook/{id}` with `{ variables }` restarts it with new
//!   variables (and the context of this request).
//! - `DELETE {base}/webhook/{id}` stops it.
//!
//! A failed delivery stops the subscription. With a termination message
//! configured, a last `{ extensions: { webhook: { termination } } }` is sent
//! when the subscription stops, with the reason.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::{AbortHandle, Abortable, BoxFuture, Either};
use serde_json::{Map, Value as Json, json};

use crate::http::{HttpRequest, HttpResponse};
use crate::rest::{Kind, json_response};
use crate::{Ctx, Engine, Error};

pub type Send = Arc<dyn Fn(String, Json) -> BoxFuture<'static, Result<(), Error>> + std::marker::Send + Sync>;
pub type Spawn = Arc<dyn Fn(BoxFuture<'static, ()>) + std::marker::Send + Sync>;
pub type Sleep = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + std::marker::Send + Sync>;
pub type NewId = Arc<dyn Fn() -> String + std::marker::Send + Sync>;

/// What the last message says when a subscription stops.
#[derive(Clone)]
pub enum Termination {
    /// `{ reason }` with the reason it stopped.
    Reason,

    /// `{ reason }` with this text.
    Text(String),

    /// Built from the reason.
    Custom(Arc<dyn Fn(&str) -> Json + std::marker::Send + Sync>),
}

#[cfg(not(target_arch = "wasm32"))]
const ID_LENGTH: usize = 30;

/// No lookalike characters or accidental words, as in the TS package.
/// https://github.com/CyberAP/nanoid-dictionary?tab=readme-ov-file#nolookalikessafe
#[cfg(not(target_arch = "wasm32"))]
const ID_ALPHABET: [char; 34] = [
    '6', '7', '8', '9', 'B', 'C', 'D', 'G', 'H', 'J', 'K', 'L', 'M', 'N', 'P', 'Q', 'R', 'T', 'W', 'b', 'c', 'd', 'g',
    'h', 'j', 'k', 'm', 'n', 'p', 'q', 'r', 't', 'w', 'z',
];

/// Webhook delivery for subscriptions (see the module docs).
#[derive(Clone)]
pub struct WebhookConfig {
    /// POSTs a JSON body to a URL. Fails on a non-2xx answer.
    pub send: Send,

    /// Runs a delivery task in the background (default: `tokio::spawn`).
    pub spawn: Spawn,

    /// Waits (default: `tokio::time::sleep`). Used for `max_lifetime`.
    pub sleep: Sleep,

    /// New subscription ids (default: random nanoids).
    pub new_id: NewId,

    /// Stops a subscription after this long.
    pub max_lifetime: Option<Duration>,

    pub termination: Option<Termination>,
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("max_lifetime", &self.max_lifetime)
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
    /// Webhooks that deliver with `send`, on tokio.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new<F, Fut>(send: F) -> Self
    where
        F: Fn(String, Json) -> Fut + std::marker::Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), Error>> + std::marker::Send + 'static,
    {
        use futures_util::FutureExt;

        Self {
            send: Arc::new(move |url, body| send(url, body).boxed()),
            spawn: Arc::new(|f| {
                tokio::spawn(f);
            }),
            sleep: Arc::new(|d| tokio::time::sleep(d).boxed()),
            new_id: Arc::new(|| nanoid::nanoid!(ID_LENGTH, &ID_ALPHABET)),
            max_lifetime: None,
            termination: None,
        }
    }

    pub fn max_lifetime(mut self, lifetime: Duration) -> Self {
        self.max_lifetime = Some(lifetime);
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
const DELIVERY: &str = "Subscription stopped due to delivery error";
const LIFETIME: &str = "Max subscription lifetime reached";

impl Engine {
    pub(crate) async fn webhook(
        &self,
        rest: &crate::RestConfig,
        config: &WebhookConfig,
        method: &str,
        segments: &[String],
        request: &HttpRequest,
        ctx: impl std::future::Future<Output = Result<Ctx, Error>>,
    ) -> HttpResponse {
        let body = || -> Result<Map<String, Json>, HttpResponse> {
            match serde_json::from_slice::<Json>(&request.body) {
                Ok(Json::Object(body)) => Ok(body),
                _ => Err(HttpResponse::error(400, "send a JSON object")),
            }
        };

        let variables = |body: &mut Map<String, Json>| match body.remove("variables") {
            Some(Json::Object(v)) => Ok(v),
            None | Some(Json::Null) => Ok(Map::new()),
            Some(_) => Err(HttpResponse::error(400, "`variables` must be an object")),
        };

        match (method, segments) {
            ("POST", []) => {
                let mut body = match body() {
                    Ok(b) => b,
                    Err(e) => return e,
                };

                let (Some(Json::String(field)), Some(Json::String(url))) =
                    (body.remove("subscription"), body.remove("url"))
                else {
                    return HttpResponse::error(400, "send `subscription` and `url`");
                };

                let variables = match variables(&mut body) {
                    Ok(v) => v,
                    Err(e) => return e,
                };

                let ctx = match ctx.await {
                    Ok(c) => c,
                    Err(e) => return self.context_failed(&e),
                };

                let id = (config.new_id)();
                match self.start_hook(rest, config, id.clone(), url, field, variables, ctx, 0) {
                    Ok(()) => json_response(200, &json!({ "id": id })),
                    Err(e) => e,
                }
            }
            ("POST", [id]) => {
                let mut body = match body() {
                    Ok(b) => b,
                    Err(e) => return e,
                };

                let variables = match variables(&mut body) {
                    Ok(v) => v,
                    Err(e) => return e,
                };

                let ctx = match ctx.await {
                    Ok(c) => c,
                    Err(e) => return self.context_failed(&e),
                };

                let Some(old) = self.webhooks.take(id, None) else {
                    return HttpResponse::error(404, format!("no subscription `{id}`"));
                };

                old.abort.abort();

                match self.start_hook(rest, config, id.clone(), old.url, old.field, variables, ctx, old.generation + 1)
                {
                    Ok(()) => json_response(200, &json!({ "id": id })),
                    Err(e) => e,
                }
            }
            ("DELETE", [id]) => {
                // stopping is idempotent: a subscription that ended already is stopped
                let Some(hook) = self.webhooks.take(id, None) else {
                    return json_response(200, &json!({ "id": id }));
                };

                hook.abort.abort();

                if let Some(message) = config.termination_message(TERMINATED) {
                    // best effort: the subscription is gone either way
                    let _ = (config.send)(hook.url, message).await;
                }

                json_response(200, &json!({ "id": id }))
            }
            ("POST", _) | ("DELETE", _) => HttpResponse::error(404, "no such route"),
            _ => HttpResponse::method_not_allowed("use POST or DELETE", "POST, DELETE"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_hook(
        &self,
        rest: &crate::RestConfig,
        config: &WebhookConfig,
        id: String,
        url: String,
        field: String,
        variables: Map<String, Json>,
        ctx: Ctx,
        generation: u64,
    ) -> Result<(), HttpResponse> {
        let Some(route) = self.routes.iter().find(|r| r.kind == Kind::Subscription && r.field == field) else {
            return Err(HttpResponse::error(404, format!("no subscription `{field}`")));
        };

        let query = route.operation(self.schema.registry(), &self.keys, rest, &variables);
        let request =
            async_graphql::Request::new(query).variables(async_graphql::Variables::from_json(Json::Object(variables)));

        let mut stream = self.execute_stream(self.session_via(ctx, "webhook"), request);
        let (abort, registration) = AbortHandle::new_pair();
        self.webhooks.0.lock().unwrap().insert(id.clone(), Hook { url: url.clone(), field, generation, abort });

        let send = config.send.clone();
        let (instance, hook_id) = (self.inner.instance.clone(), id.clone());
        let deliver = async move {
            while let Some(response) = stream.next().await {
                let body = serde_json::to_value(&response).unwrap_or(Json::Null);
                let span = crate::telemetry::span!(
                    parent: None,
                    "rumble.webhook.deliver",
                    rumble.instance = instance.as_str(),
                    rumble.webhook.id = hook_id.as_str(),
                    server.address = host(&url),
                );

                if let Err(e) = tracing::Instrument::instrument(send(url.clone(), body), span.clone()).await {
                    crate::telemetry::fail(&span, e.message());
                    return DELIVERY;
                }
            }

            COMPLETED
        };

        let lifetime = match config.max_lifetime {
            Some(d) => Either::Left((config.sleep)(d)),
            None => Either::Right(futures_util::future::pending()),
        };

        let hooks = self.webhooks.clone();
        let spawn = config.spawn.clone();
        let config = config.clone();
        let task = async move {
            let reason = match futures_util::future::select(Box::pin(deliver), lifetime).await {
                Either::Left((reason, _)) => reason,
                Either::Right(_) => LIFETIME,
            };

            if let Some(hook) = hooks.take(&id, Some(generation))
                && let Some(message) = config.termination_message(reason)
            {
                let _ = (config.send)(hook.url, message).await;
            }
        };

        spawn(Box::pin(async move {
            let _ = Abortable::new(task, registration).await;
        }));

        Ok(())
    }
}

/// The host of a webhook URL, without credentials or path.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.rsplit_once('@').map_or(authority, |(_, h)| h)
}
