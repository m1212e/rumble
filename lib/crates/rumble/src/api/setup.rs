//! Setting up an instance: `rumble::rumble()`, the Rust twin of TS'
//! `await rumble({...})`, with the same option names.
//!
//! ```ignore
//! let r = rumble::rumble()
//!     .models(toasty::models!(User, Post))
//!     .driver(PostgreSQL::new(url)?)
//!     .context(|req: RequestHead| async move { Ok(Me { id: user_from(&req.headers)? }) })
//!     .connect()
//!     .await?;
//! ```

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use crate::engine::sql_bridge::Bridge;
use crate::engine::{AiDetect, Builder, DatabaseError, Runtime};
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver};
use tokio::runtime::Handle;

use crate::api::context::{ContextFn, context_fn};
use crate::api::{
    Cors, Ctx, Error, ErrorReport, Limits, McpCall, McpCallHook, McpConfig, PubSubBackend, RequestHead, RestConfig,
    Rumble, Search, SharedReads, TelemetryConfig, column_scalars, ui,
};
use crate::change_feed::ChangeFeed;
use crate::engine::meta::ModelHints;

#[cfg(feature = "runtime-schema")]
use crate::api::runtime_schema::{Configure, Pooled, Runtime as Tables, RuntimeSchema};

/// Creates a rumble instance: sets the engine-wide options and, with
/// `connect()`, connects to the database. Configure abilities, objects and fields on the
/// returned [`Rumble`].
///
/// ```ignore
/// let r = rumble::rumble().models(toasty::models!(Post)).driver(driver).connect().await?;
/// ```
#[bon::builder(builder_type = Setup, finish_fn = connect, state_mod = setup_state)]
pub async fn rumble<D: Driver>(
    /// Set with [`Setup::context`].
    #[builder(field)]
    context: Option<ContextFn>,
    /// Set with [`Setup::is_ai`].
    #[builder(field)]
    is_ai: Option<AiDetect>,
    /// Set with [`Setup::runtime_schema`].
    #[cfg(feature = "runtime-schema")]
    #[builder(field)]
    runtime_schema: Option<RuntimeSchema>,
    /// Set with [`Setup::configure`].
    #[cfg(feature = "runtime-schema")]
    #[builder(field)]
    configure: Option<Configure>,
    /// The models to serve: `toasty::models!(User, Post)`.
    models: toasty::ModelSet,
    /// How to reach the database, e.g. `toasty_driver_postgresql::PostgreSQL::new(url)?`.
    driver: D,
    /// The most rows a list returns to a client, whatever it asks for (default
    /// 100). The limit of a rule takes its place, and `None` lifts it.
    #[builder(with = |rows: impl Into<Option<i64>>| rows.into())]
    default_limit: Option<Option<i64>>,
    /// Fuzzy search (pg_trgm) on list queries and relations. Off by default;
    /// pass `true` to turn it on, or a [`Search`] to set the threshold. The
    /// extension is installed at the start if it is missing.
    #[builder(into, default)]
    search: Toggle<Search>,
    /// Shows how the API is built: GraphiQL, the OpenAPI document and its
    /// explorer, introspection, and name suggestions in errors. Off by default.
    #[builder(default)]
    api_docs: bool,
    /// Shows clients the messages of internal errors, which can hold SQL and
    /// secrets, in place of "Unexpected error.". For development; off by default.
    #[builder(default)]
    expose_errors: bool,
    /// What requests may ask for, e.g. depth 6 and complexity 5000 by default.
    /// [`Limits::development`] has none on documents.
    limits: Option<Limits>,
    /// Sees every internal error, inside the operation's span; clients get
    /// "Unexpected error." unless `expose_errors` is on. Internal errors are also
    /// logged as `tracing` error events.
    #[builder(with = |f: impl Fn(&Error) + Send + Sync + 'static| Arc::new(f) as ErrorReport)]
    on_error: Option<ErrorReport>,
    /// Which other origins may call the API; without it no CORS headers are sent.
    cors: Option<Cors>,
    /// Compresses responses over 1 KiB with gzip for clients that accept
    /// it (default true; turn it off when a proxy in front compresses).
    #[builder(default = true)]
    compression: bool,
    /// REST routes next to GraphQL, one per root field. Off by default; pass
    /// `true` to serve them at `/api`, or a [`RestConfig`].
    #[builder(into, default)]
    rest: Toggle<RestConfig>,
    /// Serves the API as MCP tools for AI agents. Off by default; pass `true`
    /// to serve them at `/mcp`, or an [`McpConfig`]. Callers over MCP are AI
    /// callers (see [`crate::ModelAbilities::hide_from_ai`]).
    #[builder(into, default)]
    mcp: Toggle<McpConfig>,
    /// Sees every MCP tool call with the caller's context, e.g. for an
    /// audit log of what agents did.
    #[builder(with = |f: impl Fn(McpCall, &Ctx) + Send + Sync + 'static| Arc::new(f) as McpCallHook)]
    on_mcp_call: Option<McpCallHook>,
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
    max_subscription_lifetime: Option<Duration>,
    /// Collects the changes arriving within this window into one query
    /// subscription run (default 100 ms; zero runs at once).
    #[builder(default = Duration::from_millis(100))]
    subscription_debounce: Duration,
    /// Lets equal query subscriptions share their runs (default true).
    #[builder(default = true)]
    multiplex_subscriptions: bool,
    /// Warns, as `tracing::warn!`, when a table has no index to find the rows
    /// of a relation by. Postgres makes none for a foreign key by itself, and
    /// then reads the whole table for each row whose related ones are asked for.
    /// Warns as well of searched columns without a trigram index. Asks the
    /// database once, after the schema is built (default true).
    #[builder(default = true)]
    missing_index_warnings: bool,
    /// Which reads go to the database together. On by default; pass `false`
    /// to send each on its own, or [`SharedReads`] for a part of it.
    #[builder(into, default = Toggle(Some(SharedReads::default())))]
    shared_reads: Toggle<SharedReads>,
    /// Follows writes made outside rumble through Postgres logical
    /// decoding (needs `wal_level = logical`). Off by default; pass `true`
    /// or a [`ChangeFeed`].
    #[builder(into, default)]
    change_feed: Toggle<ChangeFeed>,
) -> Result<Rumble, Error> {
    let runtime = tokio_runtime()?;
    let driver: Arc<dyn Driver> = Arc::new(driver);
    #[cfg(feature = "runtime-schema")]
    let (driver, reading) = match &runtime_schema {
        Some(_) => (Arc::new(Pooled::new(SharedDriver(driver.clone()))) as Arc<dyn Driver>, SharedDriver(driver)),
        None => (driver.clone(), SharedDriver(driver)),
    };

    let prepare = move |models: toasty::ModelSet, described: ModelHints| {
        let driver = SharedDriver(driver.clone());
        let runtime = runtime.clone();
        let (search, limits, on_error) = (search.0.clone(), limits.clone(), on_error.clone());
        let (cors, rest, mcp) = (cors.clone(), rest.0.clone(), mcp.0.clone());
        let (on_mcp_call, pubsub, telemetry) = (on_mcp_call.clone(), pubsub.clone(), telemetry.clone());
        let (instance, shared_reads) = (instance.clone(), shared_reads.0.clone());
        let (change_feed, is_ai) = (change_feed.0.clone(), is_ai.clone());

        async move {
            let mut db = toasty::Db::builder();
            db.models(models);

            let db = db.build(Bridge(driver)).await?;
            let (mut hints, scalars) = column_scalars::of(&db.schema().app)?;
            hints.join(described);

            let mut b = Builder::with_hints(db, &hints, runtime)?;
            scalars.into_iter().for_each(|scalar| (scalar.register)(&mut b.schema.types));
            b.default_limit = default_limit.unwrap_or(b.default_limit);
            b.schema.search = search;
            b.schema.limits = limits.unwrap_or_default();
            b.schema.errors.report = on_error;
            b.schema.errors.mask = !expose_errors;
            b.schema.api_docs = api_docs;
            b.http.cors = cors;
            b.http.compression = compression;
            b.http.rest = rest.map(with_lookup);
            b.http.mcp = mcp;
            b.on_mcp_call = on_mcp_call;
            b.pubsub = pubsub;
            b.telemetry = telemetry.unwrap_or_default();
            b.instance = instance.unwrap_or(b.instance);
            b.max_subscription_lifetime = max_subscription_lifetime.filter(|d| !d.is_zero());
            b.subscription_debounce = Some(subscription_debounce).filter(|d| !d.is_zero());
            b.multiplex_subscriptions = multiplex_subscriptions;
            b.shared_reads = shared_reads;
            b.missing_index_warnings = missing_index_warnings;
            b.change_feed = change_feed;
            b.ai_detect = is_ai;
            b.ui_assets = ui::assets();
            b.read_database_error = read_database_error;
            Ok::<_, Error>(b)
        }
    };

    #[cfg(feature = "runtime-schema")]
    if let Some(schema) = runtime_schema {
        let prepare = Arc::new(move |models, hints| -> crate::BoxFuture<_> { Box::pin(prepare(models, hints)) });
        let tables = Tables::new(schema, models, prepare, configured(configure)?, reader(reading).await?)?;
        return Rumble::with_runtime(tables, context).await;
    }

    let b = prepare(models, ModelHints::default()).await?;
    Ok(Rumble::new(b, context))
}

#[cfg(feature = "runtime-schema")]
fn configured(configure: Option<Configure>) -> Result<Configure, Error> {
    configure.ok_or_else(|| {
        Error::new("with `runtime_schema`, `configure` has to set the API up: it is built again when tables change")
    })
}

/// What reads the tables of a runtime schema.
#[cfg(feature = "runtime-schema")]
async fn reader(driver: impl Driver) -> Result<toasty::Db, Error> {
    let mut db = toasty::Db::builder();
    db.models(toasty::ModelSet::new()).max_pool_size(2);
    Ok(db.build(Bridge(driver)).await?)
}

/// One driver for the connections of several [`toasty::Db`].
#[derive(Debug)]
struct SharedDriver(Arc<dyn Driver>);

#[async_trait::async_trait]
impl Driver for SharedDriver {
    fn url(&self) -> Cow<'_, str> {
        self.0.url()
    }

    fn capability(&self) -> &'static Capability {
        self.0.capability()
    }

    async fn connect(&self, cx: &ConnectContext) -> toasty_core::Result<Box<dyn Connection>> {
        self.0.connect(cx).await
    }

    fn max_connections(&self) -> Option<usize> {
        self.0.max_connections()
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        self.0.reset_db().await
    }
}

/// Has webhooks look up where their targets are, unless they bring a way to.
fn with_lookup(mut rest: RestConfig) -> RestConfig {
    if let Some(webhooks) = rest.webhooks.take_if(|webhooks| webhooks.resolve.is_none()) {
        rest.webhooks = Some(webhooks.resolve(|host| async move {
            // any port will do, it needs one
            let found = tokio::net::lookup_host((host, 443)).await;
            found.map(|all| all.map(|at| at.ip()).collect()).map_err(|_| Error::new("the host of `url` was not found"))
        }));
    }

    rest
}

/// See [`Builder::read_database_error`].
fn read_database_error(e: &(dyn std::error::Error + 'static)) -> Option<DatabaseError> {
    let e = e.downcast_ref::<tokio_postgres::Error>()?.as_db_error()?;
    let text = |text: Option<&str>| text.map(str::to_owned);

    Some(DatabaseError {
        code: e.code().code().to_owned(),
        table: text(e.table()),
        constraint: text(e.constraint()),
        column: text(e.column()),
    })
}

/// Turns a part of rumble on with `true`, off with `false`, or on with its own
/// options.
///
/// ```ignore
/// rumble::rumble().rest(true).mcp(McpConfig::default().mutations())
/// ```
pub struct Toggle<T>(Option<T>);

impl<T> Default for Toggle<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> From<T> for Toggle<T> {
    fn from(options: T) -> Self {
        Self(Some(options))
    }
}

/// One type at a time, as `bool` could be a `T` as well.
macro_rules! toggle_with_bool {
    ($($options:ty),*) => {
        $(impl From<bool> for Toggle<$options> {
            fn from(on: bool) -> Self {
                Self(on.then(Default::default))
            }
        })*
    };
}

toggle_with_bool!(SharedReads, Search, RestConfig, McpConfig, ChangeFeed);

/// Background tasks and timers on the tokio runtime the setup runs in.
fn tokio_runtime() -> Result<Runtime, Error> {
    let handle = Handle::try_current().map_err(|_| Error::new("rumble needs a tokio runtime: set it up inside one"))?;
    let timers = handle.clone();

    Ok(Runtime::new(
        move |task| drop(handle.spawn(task)),
        move |time| {
            let _inside = timers.enter();
            Box::pin(tokio::time::sleep(time))
        },
    ))
}

impl<D: Driver, S: setup_state::State> Setup<D, S> {
    /// Serves the tables of a Postgres schema besides the models, and follows its
    /// changes while the app runs. Needs [`configure`](Self::configure).
    #[cfg(feature = "runtime-schema")]
    pub fn runtime_schema(mut self, schema: RuntimeSchema) -> Self {
        self.runtime_schema = Some(schema);
        self
    }

    /// Sets up abilities, objects and fields, with a `runtime_schema`: it runs
    /// whenever the API is built, and must do nothing else.
    #[cfg(feature = "runtime-schema")]
    pub fn configure(mut self, configure: impl Fn(&Rumble) + Send + Sync + 'static) -> Self {
        self.configure = Some(Arc::new(move |r| {
            configure(r);
            Ok(())
        }));
        self
    }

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
        self.context = Some(context_fn(context));
        self
    }

    /// Tells AI callers apart by their context, e.g. an agent's token on
    /// the GraphQL endpoint. Requests over MCP always are AI callers, and so
    /// is a context of another type than `is_ai` takes.
    ///
    /// ```ignore
    /// .is_ai(|me: &Me| me.is_agent)
    /// ```
    pub fn is_ai<C: Send + Sync + 'static>(mut self, is_ai: impl Fn(&C) -> bool + Send + Sync + 'static) -> Self {
        self.is_ai = Some(Arc::new(move |ctx: &Ctx| ctx.downcast_ref::<C>().is_none_or(&is_ai)));
        self
    }
}
