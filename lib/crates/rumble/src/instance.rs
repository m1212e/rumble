//! The rumble instance: configured with abilities, objects and fields, then
//! served. The schema is built on the first request (or [`Rumble::build`]).

use std::sync::{Arc, Mutex, OnceLock};

use http::{Extensions, HeaderMap, Method, Uri};

use crate::{BoxFuture, Builder, Ctx, Engine, Error, Json, Session};

/// What the `context` option sees of a request. For a WebSocket it is the
/// upgrade request, with what the client sent on connecting.
#[derive(Debug, Clone)]
pub struct RequestHead {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,

    /// What middleware put on the request (e.g. the signed-in user).
    pub extensions: Extensions,

    /// The payload of the WebSocket `connection_init` message.
    pub connection_params: Option<Json>,

    /// The request came over MCP: an AI agent calls. Put it into your
    /// context if your rules should treat agents differently.
    pub mcp: bool,
}

/// Builds the request context from a request.
pub(crate) type ContextFn = Arc<dyn Fn(RequestHead) -> BoxFuture<Result<Ctx, Error>> + Send + Sync>;

/// A rumble instance. Configure it (abilities, objects, queries, fields),
/// then serve it with [`crate::axum::router`] or [`crate::tower::service`].
///
/// ```ignore
/// let r = rumble::rumble().models(toasty::models!(Post)).driver(driver).build().await?;
/// r.abilities::<Post>().allow("read");
/// r.implement_object::<Post>();
/// r.implement_query::<Post>();
/// ```
///
/// Cloning is cheap: clones share the instance.
#[derive(Clone)]
pub struct Rumble(Arc<Shared>);

struct Shared {
    /// The configuration until the schema is built.
    builder: Mutex<Option<Builder>>,

    engine: OnceLock<Result<Engine, Error>>,
    #[cfg_attr(not(feature = "tower"), allow(dead_code))]
    context: ContextFn,
}

/// A typed context function, type-erased.
pub(crate) fn context_fn<C, F, Fut>(context: F) -> ContextFn
where
    C: Send + Sync + 'static,
    F: Fn(RequestHead) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<C, Error>> + Send + 'static,
{
    Arc::new(move |head| {
        let fut = context(head);
        Box::pin(async move { fut.await.map(|c| Arc::new(c) as Ctx) })
    })
}

fn unit_context() -> ContextFn {
    Arc::new(|_| Box::pin(async { Ok(Arc::new(()) as Ctx) }))
}

impl Rumble {
    pub(crate) fn new(builder: Builder, context: Option<ContextFn>) -> Self {
        Self(Arc::new(Shared {
            builder: Mutex::new(Some(builder)),
            engine: OnceLock::new(),
            context: context.unwrap_or_else(unit_context),
        }))
    }

    /// Runs `f` on the configuration; panics once the schema is built.
    pub(crate) fn configure<T>(&self, what: &str, f: impl FnOnce(&mut Builder) -> T) -> T {
        let mut guard = self.0.builder.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(builder) => f(builder),
            None => panic!("rumble: {what} must be called before the first request"),
        }
    }

    /// Builds the schema now instead of on the first request, to fail early.
    ///
    /// ```ignore
    /// r.build()?;
    /// ```
    pub fn build(&self) -> Result<(), Error> {
        self.try_engine().map(|_| ())
    }

    pub(crate) fn try_engine(&self) -> Result<Engine, Error> {
        self.0
            .engine
            .get_or_init(|| {
                let builder = self.0.builder.lock().unwrap_or_else(|e| e.into_inner()).take();
                builder.ok_or_else(|| Error::internal("rumble: the schema is being built")).and_then(Builder::finish)
            })
            .clone()
    }

    /// The built engine; panics when the schema can't be built.
    pub(crate) fn engine(&self) -> Engine {
        self.try_engine().unwrap_or_else(|e| panic!("rumble: building the schema failed: {e}"))
    }

    #[cfg_attr(not(feature = "tower"), allow(dead_code))]
    pub(crate) fn context_fn(&self) -> ContextFn {
        self.0.context.clone()
    }

    /// Starts a request for the caller described by `ctx`, for
    /// [`execute`](Self::execute).
    ///
    /// ```ignore
    /// let session = r.session(Arc::new(Me { user_id: 1 }));
    /// ```
    pub fn session(&self, ctx: Ctx) -> Arc<Session> {
        self.engine().session(ctx)
    }

    /// Runs a GraphQL request without HTTP, e.g. in tests.
    ///
    /// ```ignore
    /// let res = r.execute(r.session(Arc::new(me)), "{ posts { id } }").await;
    /// ```
    pub async fn execute(
        &self,
        session: Arc<Session>,
        request: impl Into<async_graphql::Request>,
    ) -> async_graphql::Response {
        match self.try_engine() {
            Ok(engine) => engine.execute(session, request).await,
            Err(e) => async_graphql::Response::from_errors(vec![async_graphql::ServerError::new(e.message(), None)]),
        }
    }

    /// Runs a GraphQL request that may be a subscription: one response per
    /// change.
    pub fn execute_stream(
        &self,
        session: Arc<Session>,
        request: impl Into<async_graphql::Request>,
    ) -> futures_util::stream::BoxStream<'static, async_graphql::Response> {
        self.engine().execute_stream(session, request)
    }

    /// Returns the GraphQL schema as SDL text.
    pub fn sdl(&self) -> String {
        self.engine().sdl()
    }

    /// Tells subscriptions that a table changed outside rumble, e.g. after
    /// raw SQL. Prefer [`updated`](Self::updated), [`inserted`](Self::inserted)
    /// or [`deleted`](Self::deleted) when you know the rows.
    ///
    /// ```ignore
    /// r.changed("posts");
    /// ```
    pub fn changed(&self, table: &str) {
        self.engine().changed(table)
    }

    /// Tells subscriptions that rows were updated outside rumble. Pass their
    /// primary keys.
    ///
    /// ```ignore
    /// r.updated("posts", [post_id]);
    /// ```
    pub fn updated<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.engine().updated(table, keys)
    }

    /// Tells subscriptions that rows were inserted outside rumble.
    pub fn inserted<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.engine().inserted(table, keys)
    }

    /// Tells subscriptions that rows were deleted outside rumble.
    pub fn deleted<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.engine().deleted(table, keys)
    }

    /// Counts the running subscriptions, e.g. for a metrics gauge.
    pub fn active_subscriptions(&self) -> usize {
        self.engine().active_subscriptions()
    }

    /// Counts groups of query subscriptions that share one run per change.
    pub fn shared_subscription_groups(&self) -> usize {
        self.engine().shared_subscription_groups()
    }

    /// Runs SQL through Toasty's raw SQL path (setup, seeding).
    pub async fn raw(&self, sql: &str) -> Result<u64, Error> {
        self.try_engine()?.raw(sql).await
    }
}
