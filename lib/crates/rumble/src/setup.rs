//! Setting up an instance: `rumble::rumble()`, the Rust twin of TS'
//! `await rumble({...})`, with the same option names.
//!
//! ```ignore
//! let r = rumble::rumble()
//!     .models(toasty::models!(User, Post))
//!     .driver(PostgreSQL::new(url)?)
//!     .context(|req: RequestHead| async move { Ok(Me { id: user_from(&req.headers)? }) })
//!     .build()
//!     .await?;
//! ```

use std::future::Future;
use std::sync::Arc;

use toasty_core::driver::Driver;

use crate::instance::ContextFn;
use crate::pubsub::PubSubBackend;
use crate::telemetry::TelemetryConfig;
use crate::{Builder, Cors, Ctx, Error, Limits, Options, RequestHead, RestConfig, Rumble, Search, Toggle};

/// Sees internal errors (see [`Setup::on_error`]).
pub type ErrorReport = Arc<dyn Fn(&Error) + Send + Sync>;

/// Creates a rumble instance: connects to your models and sets the
/// engine-wide options. Configure abilities, objects and fields on the
/// returned [`Rumble`].
///
/// ```ignore
/// let r = rumble::rumble().models(toasty::models!(Post)).driver(driver).build().await?;
/// ```
#[bon::builder(builder_type = Setup, finish_fn = build, state_mod = setup_state)]
pub async fn rumble<D: Driver>(
    /// Set with [`Setup::context`].
    #[builder(field)]
    context: Option<ContextFn>,
    /// Set with [`Setup::is_ai`].
    #[builder(field)]
    is_ai: Option<crate::AiDetect>,
    /// The models to serve: `toasty::models!(User, Post)`.
    models: toasty::ModelSet,
    /// How to reach the database, e.g. `toasty_driver_postgresql::PostgreSQL::new(url)?`.
    driver: D,
    /// Caps list reads that ask for no limit.
    default_limit: Option<i64>,
    /// Fuzzy search (pg_trgm) on list queries and relations.
    search: Option<Search>,
    /// Discloses the API's structure: introspection, GraphiQL, unmasked
    /// internal errors, and no `limits`. Off by default.
    #[builder(default)]
    api_docs: bool,
    /// Request limits while `api_docs` is off. Defaults: depth 6, complexity
    /// 5000, 50 directives.
    limits: Option<Limits>,
    /// Sees every internal error, inside the operation's span; clients get
    /// "Unexpected error." unless `api_docs` is on. Internal errors are also
    /// logged as `tracing` error events.
    #[builder(with = |f: impl Fn(&Error) + Send + Sync + 'static| Arc::new(f) as ErrorReport)]
    on_error: Option<ErrorReport>,
    /// Which other origins may call the API; without it no CORS headers are sent.
    cors: Option<Cors>,
    /// Compresses responses over 1 KiB with gzip for clients that accept
    /// it (default true; turn it off when a proxy in front compresses).
    compression: Option<bool>,
    /// REST routes next to GraphQL, one per root field.
    rest: Option<RestConfig>,
    /// Serves the API as MCP tools for AI agents at `/mcp`. Callers over MCP
    /// are AI callers (see [`crate::ModelAbilities::hide_from_ai`]).
    mcp: Option<crate::McpConfig>,
    /// Sees every MCP tool call with the caller's context, e.g. for an
    /// audit log of what agents did.
    #[builder(with = |f: impl Fn(crate::McpCall, &crate::Ctx) + Send + Sync + 'static| Arc::new(f) as crate::McpCallHook)]
    on_mcp_call: Option<crate::McpCallHook>,
    /// Shares changes with other instances so their query subscriptions see them:
    /// [`crate::pubsub::PostgresPubSub`], [`crate::pubsub::RedisPubSub`] or your own.
    #[builder(with = |p: impl PubSubBackend| Arc::new(p) as Arc<dyn PubSubBackend>)]
    pubsub: Option<Arc<dyn PubSubBackend>>,
    /// What operation spans carry (see [`crate::telemetry`]).
    telemetry: Option<TelemetryConfig>,
    /// Names this instance in traces (`rumble.instance`) and pubsub
    /// messages, e.g. the pod name. Random by default.
    #[builder(into)]
    instance: Option<String>,
    /// Ends every subscription after this long with the error code
    /// `SUBSCRIPTION_EXPIRED`, so clients resubscribe. Off by default.
    max_subscription_lifetime: Option<std::time::Duration>,
    /// Collects the changes arriving within this window into one query
    /// subscription run (default 100 ms; zero runs at once).
    subscription_debounce: Option<std::time::Duration>,
    /// Lets equal query subscriptions share their runs (default true).
    multiplex_subscriptions: Option<bool>,
    /// Follows writes made outside rumble through Postgres logical
    /// decoding (needs `wal_level = logical`).
    change_feed: Option<crate::change_feed::ChangeFeed>,
) -> Result<Rumble, Error> {
    let mut db = toasty::Db::builder();
    db.models(models);

    let db = db.build(crate::sql_bridge::Bridge(driver)).await?;
    let mut b = Builder::new(db, &Default::default())?;
    b.configure(Options {
        default_limit,
        search: search.map(Toggle::With),
        api_docs: Some(api_docs),
        limits,
        cors,
        compression,
        rest: rest.map(Toggle::With),
        mcp: mcp.map(Toggle::With),
        max_subscription_lifetime_seconds: max_subscription_lifetime.map(|d| d.as_secs_f64()),
        subscription_debounce_ms: subscription_debounce.map(|d| d.as_secs_f64() * 1000.0),
        multiplex_subscriptions,
        change_feed: change_feed.map(Toggle::With),
    });

    b.schema.errors.report = on_error;
    b.on_mcp_call = on_mcp_call;
    b.pubsub = pubsub;
    b.telemetry = telemetry.unwrap_or_default();

    if let Some(instance) = instance {
        b.instance = instance;
    }

    b.ai_detect = is_ai;
    Ok(Rumble::new(b, context))
}

impl<D: Driver, S: setup_state::State> Setup<D, S> {
    /// Builds what your abilities and resolvers know about the caller from
    /// the request. Without it the context is `()`.
    ///
    /// ```ignore
    /// .context(|req: RequestHead| async move { Ok(Me { user_id: user_from(&req.headers)? }) })
    /// ```
    pub fn context<C, F, Fut>(mut self, context: F) -> Self
    where
        C: Send + Sync + 'static,
        F: Fn(RequestHead) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<C, Error>> + Send + 'static,
    {
        self.context = Some(crate::instance::context_fn(context));
        self
    }

    /// Tells AI callers apart by their context, e.g. an agent's token on
    /// the GraphQL endpoint. Requests over MCP always are AI callers.
    ///
    /// ```ignore
    /// .is_ai(|me: &Me| me.is_agent)
    /// ```
    pub fn is_ai<C: Send + Sync + 'static>(mut self, is_ai: impl Fn(&C) -> bool + Send + Sync + 'static) -> Self {
        self.is_ai = Some(Arc::new(move |ctx: &Ctx| ctx.downcast_ref::<C>().is_some_and(&is_ai)));
        self
    }
}

impl Search {
    /// Search with the similarity (0 to 1) a row needs to match.
    pub fn threshold(threshold: f64) -> Self {
        Self { threshold: Some(threshold) }
    }
}

impl Cors {
    /// Lets these origins call the API.
    pub fn origins<S: Into<String>>(origins: impl IntoIterator<Item = S>) -> Self {
        Self { origins: origins.into_iter().map(Into::into).collect(), ..Default::default() }
    }

    /// Lets any origin call the API (without credentials).
    pub fn any() -> Self {
        Self::origins(["*"])
    }

    /// Lets the browser send cookies and authorization headers.
    pub fn credentials(mut self) -> Self {
        self.credentials = true;
        self
    }

    /// Request headers the browser may send (default: whatever it asks for).
    pub fn allowed_headers<S: Into<String>>(mut self, headers: impl IntoIterator<Item = S>) -> Self {
        self.allowed_headers = Some(headers.into_iter().map(Into::into).collect());
        self
    }

    /// Seconds a preflight answer may be cached.
    pub fn max_age(mut self, seconds: u32) -> Self {
        self.max_age = Some(seconds);
        self
    }
}

impl RestConfig {
    /// Where the routes live (default `/api`).
    pub fn base_path(mut self, path: impl Into<String>) -> Self {
        self.base_path = path.into();
        self
    }

    /// Levels of relations returned in full before related rows come as
    /// their primary key only (default 0, as in SOFA).
    pub fn relation_depth(mut self, depth: usize) -> Self {
        self.relation_depth = depth;
        self
    }

    /// Delivers subscriptions to webhooks under `{base_path}/webhook`.
    pub fn webhooks(mut self, webhooks: crate::WebhookConfig) -> Self {
        self.webhooks = Some(webhooks);
        self
    }
}
