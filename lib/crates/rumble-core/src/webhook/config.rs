//! How webhooks are delivered, and how long they run.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value as Json, json};

use crate::{BoxFuture, Error};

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

    /// What a last message says when a subscription stops; none is sent without.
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
    pub(super) async fn announce_end(&self, url: String, reason: &str) {
        if let Some(message) = self.termination_message(reason) {
            let _ = (self.deliver)(url, message).await;
        }
    }
}
