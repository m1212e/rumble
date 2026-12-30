//! How webhooks are delivered, and how long they run.

use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderMap, Response};

use super::Resolve;
use crate::engine::{BoxFuture, Error};

/// See [`WebhookConfig::max_active`].
pub const DEFAULT_MAX_ACTIVE: usize = 1000;

/// See [`WebhookConfig::retry_waits`].
const DEFAULT_RETRY_WAITS: [u64; 5] = [1, 5, 15, 30, 60];

/// POSTs a body with these headers to a URL.
pub type Deliver = Arc<dyn Fn(String, String, HeaderMap) -> BoxFuture<Result<Response<()>, Error>> + Send + Sync>;

/// Webhook delivery for subscriptions (see the module docs).
#[derive(Clone)]
pub struct WebhookConfig {
    /// POSTs a message: the URL, the body as it was signed, and the headers. The
    /// answer needs the status and the headers of the target's. Follow no
    /// redirects.
    pub deliver: Deliver,

    /// Looks up the addresses of a target. Without it, and without `any_target`,
    /// only targets given by their address work.
    pub resolve: Option<Resolve>,

    /// Also takes targets over plain http, and on private addresses that
    /// only this server can reach. The URL comes from the caller.
    pub any_target: bool,

    /// Asks a target first whether it wants the messages, by the endpoint
    /// verification of Standard Webhooks. The caller has to bring a secret then
    /// that the target knows.
    pub verify_targets: bool,

    /// How long to wait before each further try of a message that failed
    /// (default 1, 5, 15, 30 and 60 seconds). The subscription ends when the last one
    /// fails.
    pub retry_waits: Vec<Duration>,

    /// Stops a subscription after this long.
    pub max_lifetime: Option<Duration>,

    /// How many subscriptions may run at once, on this instance and for all
    /// callers together (default 1000). More are refused with 429.
    pub max_active: Option<usize>,
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("any_target", &self.any_target)
            .field("verify_targets", &self.verify_targets)
            .field("retry_waits", &self.retry_waits)
            .field("max_lifetime", &self.max_lifetime)
            .field("max_active", &self.max_active)
            .finish_non_exhaustive()
    }
}

impl WebhookConfig {
    /// Webhooks that deliver with `deliver`, which POSTs a body with headers to
    /// a URL and returns the target's answer.
    pub fn new<F, Fut>(deliver: F) -> Self
    where
        F: Fn(String, String, HeaderMap) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Response<()>, Error>> + Send + 'static,
    {
        Self {
            deliver: Arc::new(move |url, body, headers| Box::pin(deliver(url, body, headers))),
            resolve: None,
            any_target: false,
            verify_targets: false,
            retry_waits: DEFAULT_RETRY_WAITS.map(Duration::from_secs).into(),
            max_lifetime: None,
            max_active: Some(DEFAULT_MAX_ACTIVE),
        }
    }

    /// Looks up the addresses of a host with `resolve`.
    pub fn resolve<F, Fut>(mut self, resolve: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<IpAddr>, Error>> + Send + 'static,
    {
        self.resolve = Some(Arc::new(move |host| Box::pin(resolve(host))));
        self
    }

    /// Also takes targets over plain http and on private addresses, e.g. in
    /// development.
    pub fn any_target(mut self) -> Self {
        self.any_target = true;
        self
    }

    /// Asks a target first whether it wants the messages.
    pub fn verify_targets(mut self) -> Self {
        self.verify_targets = true;
        self
    }

    /// Waits this long before each further try of a message.
    pub fn retry_waits(mut self, waits: impl IntoIterator<Item = Duration>) -> Self {
        self.retry_waits = waits.into_iter().collect();
        self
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
}
