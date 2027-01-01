//! The rumble instance: configured with abilities, objects and fields, then
//! served. The schema is built on the first request (or [`Rumble::build`]).

use std::sync::{Arc, Mutex, RwLock};

use crate::engine::async_graphql::{Request, Response, ServerError};
use crate::engine::pubsub::ChangeKind;
use crate::engine::{Builder, Caller, Engine};
use futures_util::stream::{self, BoxStream, StreamExt};

#[cfg(feature = "tower")]
use crate::api::BoxFuture;
use crate::api::context::{ContextFn, unit_context};
use crate::api::{Ctx, Error, Json, Session, running};

#[cfg(feature = "runtime-schema")]
use crate::api::{SchemaRefresh, runtime_schema, runtime_schema::Runtime};

/// A rumble instance. Configure it (abilities, objects, queries, fields),
/// then serve it with [`crate::axum::router`] or [`crate::tower::service`].
///
/// ```ignore
/// let r = rumble::rumble().models(toasty::models!(Post)).driver(driver).connect().await?;
/// r.abilities::<Post>().allow("read");
/// r.implement_object::<Post>();
/// r.implement_query::<Post>();
/// ```
///
/// Cloning is cheap: clones share the instance.
#[derive(Clone)]
pub struct Rumble(Arc<Shared>);

pub(crate) struct Shared {
    /// The configuration until the schema is built.
    builder: Mutex<Option<Builder>>,

    /// The engine with the models. With a runtime schema, requests that need its
    /// tables get another one.
    engine: RwLock<Option<Result<Engine, Error>>>,

    /// The instance this one was only made for to configure it. What the host
    /// keeps of it, e.g. in a resolver, leads there once it is built.
    live: Option<Arc<Shared>>,

    #[cfg(feature = "runtime-schema")]
    runtime: std::sync::OnceLock<Arc<Runtime>>,

    #[cfg_attr(not(feature = "tower"), allow(dead_code))]
    context: ContextFn,
}

impl Shared {
    fn new(builder: Option<Builder>, context: ContextFn, live: Option<Arc<Shared>>) -> Arc<Self> {
        Arc::new(Self {
            builder: Mutex::new(builder),
            engine: RwLock::default(),
            live,
            #[cfg(feature = "runtime-schema")]
            runtime: Default::default(),
            context,
        })
    }

    /// The engine, if it is built.
    pub(crate) fn current(&self) -> Option<Engine> {
        if let Some(live) = &self.live {
            return live.current();
        }

        self.engine.read().unwrap_or_else(|e| e.into_inner()).as_ref()?.as_ref().ok().cloned()
    }

    /// The tables made at runtime.
    #[cfg(feature = "runtime-schema")]
    pub(crate) fn runtime(&self) -> Option<&Arc<Runtime>> {
        self.live.as_deref().unwrap_or(self).runtime.get()
    }

    fn engine(&self) -> Result<Engine, Error> {
        if let Some(live) = &self.live {
            return live.engine();
        }

        if let Some(built) = &*self.engine.read().unwrap_or_else(|e| e.into_inner()) {
            return built.clone();
        }

        let mut engine = self.engine.write().unwrap_or_else(|e| e.into_inner());
        let build = || {
            let builder = self.builder.lock().unwrap_or_else(|e| e.into_inner()).take();
            builder.ok_or_else(|| Error::internal("rumble: the schema is being built")).and_then(Builder::finish)
        };

        engine.get_or_insert_with(build).clone()
    }
}

#[cfg(feature = "runtime-schema")]
impl Rumble {
    /// Builds the API for the models, and follows the tables of the schema.
    pub(crate) async fn with_runtime(runtime: Runtime, context: Option<ContextFn>) -> Result<Self, Error> {
        let runtime = Arc::new(runtime);
        let live = Shared::new(None, context.unwrap_or_else(unit_context), None);
        let engine = runtime.base(&live).await?;
        *live.engine.write().unwrap_or_else(|e| e.into_inner()) = Some(Ok(engine));
        runtime.refresh(None).await?;
        let _ = live.runtime.set(runtime);
        tokio::spawn(crate::api::runtime_schema::watch(Arc::downgrade(&live)));
        Ok(Self(live))
    }

    /// Stands in for `live` while `builder` is configured.
    pub(crate) fn staged(builder: Builder, live: Arc<Shared>) -> Self {
        Self(Shared::new(Some(builder), live.context.clone(), Some(live)))
    }

    pub(crate) fn finish_staged(&self) -> Result<Engine, Error> {
        let builder = self.0.builder.lock().unwrap_or_else(|e| e.into_inner()).take();
        builder.ok_or_else(|| Error::internal("rumble: the schema is being built"))?.finish()
    }

    /// Looks for changes of the runtime schema now, in every table.
    pub async fn refresh_schema(&self) -> Result<SchemaRefresh, Error> {
        self.runtime()?.refresh(None).await
    }

    /// Looks for changes of these tables only, by their names in the database:
    /// quick however many there are.
    pub async fn refresh_tables<S: Into<String>>(
        &self,
        tables: impl IntoIterator<Item = S>,
    ) -> Result<SchemaRefresh, Error> {
        let names: Vec<String> = tables.into_iter().map(Into::into).collect();
        self.runtime()?.refresh(Some(&names)).await
    }

    /// How many tables made at runtime it knows, and how many small APIs it keeps
    /// for requests that need some of them, e.g. for a metrics gauge.
    pub fn runtime_tables(&self) -> (usize, usize) {
        self.0.runtime().map_or((0, 0), |runtime| runtime.sizes())
    }

    /// [`sdl`](Self::sdl) with these tables made at runtime, by their names in the
    /// API. It is for the app: no rule is asked who may read them.
    pub async fn sdl_with<S: Into<String>>(&self, tables: impl IntoIterator<Item = S>) -> Result<String, Error> {
        let names = tables.into_iter().map(Into::into).collect();
        Ok(self.runtime()?.engine_with(self.live(), &names).await?.sdl())
    }

    fn runtime(&self) -> Result<&Arc<Runtime>, Error> {
        self.0.runtime().ok_or_else(|| Error::new("there is no runtime schema"))
    }

    fn live(&self) -> &Arc<Shared> {
        self.0.live.as_ref().unwrap_or(&self.0)
    }
}

/// The engine for a request. Those with tables made at runtime are only built
/// when one asks for them, and has a caller who may read them.
impl Rumble {
    #[cfg(feature = "runtime-schema")]
    async fn engine_for_operation(&self, request: &Request, caller: &Caller) -> Result<Engine, Error> {
        if let Some(runtime) = self.0.runtime() {
            let words = runtime_schema::in_operation(request);
            if let Some(engine) = runtime.engine(self.live(), &words, caller).await? {
                return Ok(engine);
            }
        }

        self.try_engine()
    }

    #[cfg(not(feature = "runtime-schema"))]
    async fn engine_for_operation(&self, _: &Request, _: &Caller) -> Result<Engine, Error> {
        self.try_engine()
    }

    /// The engine for an HTTP request, and the context if it took one to choose.
    /// When that fails, the engine with the models answers with the error.
    #[cfg(all(feature = "runtime-schema", feature = "tower"))]
    pub(crate) async fn engine_for_http(
        &self,
        request: &crate::engine::HttpRequest,
        context: impl FnOnce() -> BoxFuture<Result<Ctx, Error>>,
    ) -> Result<(Engine, Option<Result<Ctx, Error>>), Error> {
        let base = self.try_engine()?;
        let Some(runtime) = self.0.runtime().filter(|_| base.asks_for_context(request)) else {
            return Ok((base, None));
        };

        let words = runtime_schema::in_http(request, base.is_document(request));
        if !runtime.names_tables(&words) {
            return Ok((base, None));
        }

        let ctx = match context().await {
            Ok(ctx) => ctx,
            Err(e) => return Ok((base, Some(Err(e)))),
        };

        let transport = if base.http_config().is_mcp(&request.url) {
            crate::engine::Transport::Mcp
        } else {
            crate::engine::Transport::GraphQl
        };
        let caller = Caller { is_ai: base.is_ai(&ctx, transport), ctx: ctx.clone() };
        let engine = runtime.engine(self.live(), &words, &caller).await?;
        Ok((engine.unwrap_or(base), Some(Ok(ctx))))
    }

    #[cfg(all(not(feature = "runtime-schema"), feature = "tower"))]
    pub(crate) async fn engine_for_http(
        &self,
        _: &crate::engine::HttpRequest,
        _: impl FnOnce() -> BoxFuture<Result<Ctx, Error>>,
    ) -> Result<(Engine, Option<Result<Ctx, Error>>), Error> {
        Ok((self.try_engine()?, None))
    }

    /// Chooses the engine for each operation of a WebSocket.
    #[cfg(feature = "axum")]
    pub(crate) fn choose(&self) -> crate::engine::ws::Choose {
        let r = self.clone();
        Arc::new(move |request, ctx| {
            let (r, request) = (r.clone(), Request::new(&request.query).variables(request.variables.clone()));
            Box::pin(async move {
                let is_ai = r.try_engine()?.is_ai(&ctx, crate::engine::Transport::WebSocket);
                r.engine_for_operation(&request, &Caller { ctx, is_ai }).await
            })
        })
    }

    /// `session` on the engine its `request` needs.
    async fn session_for(&self, session: Arc<Session>, request: &Request) -> Result<Arc<Session>, Error> {
        let caller = Caller { ctx: session.ctx(), is_ai: session.is_ai() };
        let engine = self.engine_for_operation(request, &caller).await?;
        Ok(if engine.is(session.engine()) { session } else { session.on(engine) })
    }

    /// The answer to a request without an engine.
    fn refused(&self, e: &Error) -> Response {
        match self.try_engine() {
            Ok(engine) => engine.never_chosen(e),
            Err(e) => Response::from_errors(vec![ServerError::new(e.message(), None)]),
        }
    }
}

impl Rumble {
    pub(crate) fn new(builder: Builder, context: Option<ContextFn>) -> Self {
        Self(Shared::new(Some(builder), context.unwrap_or_else(unit_context), None))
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
        self.0.engine()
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
    pub async fn execute(&self, session: Arc<Session>, request: impl Into<Request>) -> Response {
        let request = request.into();
        match self.session_for(session, &request).await {
            Ok(session) => session.engine().clone().execute(session, request).await,
            Err(e) => self.refused(&e),
        }
    }

    /// Runs a GraphQL request that may be a subscription: one response per
    /// change.
    pub fn execute_stream(&self, session: Arc<Session>, request: impl Into<Request>) -> BoxStream<'static, Response> {
        let (r, request) = (self.clone(), request.into());
        let responses = async move {
            match r.session_for(session, &request).await {
                Ok(session) => session.engine().clone().execute_stream(session, request),
                Err(e) => stream::once(std::future::ready(r.refused(&e))).boxed(),
            }
        };

        stream::once(responses).flatten().boxed()
    }

    /// Returns the GraphQL schema as SDL text.
    pub fn sdl(&self) -> String {
        self.engine().sdl()
    }

    /// Ends the webhook subscriptions, waiting a few seconds at most until
    /// their targets know. Call it when the server shuts down.
    ///
    /// ```ignore
    /// axum::serve(listener, app).with_graceful_shutdown(signal).await?;
    /// r.close().await;
    /// ```
    pub async fn close(&self) {
        if let Some(engine) = self.built() {
            engine.close().await;
        }
    }

    /// Tells subscriptions that a table changed outside rumble, e.g. after
    /// raw SQL. Prefer [`updated`](Self::updated), [`inserted`](Self::inserted)
    /// or [`deleted`](Self::deleted) when you know the rows.
    ///
    /// ```ignore
    /// r.changed("posts");
    /// ```
    pub fn changed(&self, table: &str) {
        let (r, table) = (self.clone(), self.name_of(table));
        running::announce(move || r.announce(|builder| builder.changed(&table), |engine| engine.changed(&table)));
    }

    /// Tells subscriptions that rows were updated outside rumble. Pass their
    /// primary keys.
    ///
    /// ```ignore
    /// r.updated("posts", [post_id]);
    /// ```
    pub fn updated<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.changed_rows(table, ChangeKind::Update, keys);
    }

    /// Tells subscriptions that rows were inserted outside rumble.
    pub fn inserted<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.changed_rows(table, ChangeKind::Insert, keys);
    }

    /// Tells subscriptions that rows were deleted outside rumble.
    pub fn deleted<K: Into<Json>>(&self, table: &str, keys: impl IntoIterator<Item = K>) {
        self.changed_rows(table, ChangeKind::Delete, keys);
    }

    fn changed_rows<K: Into<Json>>(&self, table: &str, kind: ChangeKind, keys: impl IntoIterator<Item = K>) {
        let (r, table) = (self.clone(), self.name_of(table));
        let keys: Vec<Json> = keys.into_iter().map(Into::into).collect();
        running::announce(move || {
            r.announce(
                |builder| builder.changed_rows(&table, kind, keys.clone()),
                |engine| engine.changed_rows(&table, kind, keys.clone()),
            );
        });
    }

    /// Tables made at runtime are announced by their name in the API.
    fn name_of(&self, table: &str) -> String {
        #[cfg(feature = "runtime-schema")]
        if let Some(name) = self.0.runtime().and_then(|runtime| runtime.name_of(table)) {
            return name;
        }

        table.to_owned()
    }

    /// Announces a change without building the schema, which may still lack
    /// fields.
    fn announce(&self, early: impl FnOnce(&mut Builder), late: impl FnOnce(&Engine)) {
        if let Some(builder) = self.0.builder.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            return early(builder);
        }

        late(&self.engine());
    }

    /// The engine, if a request or [`build`](Self::build) asked for it.
    fn built(&self) -> Option<Engine> {
        self.0.current()
    }

    /// Counts the running subscriptions, e.g. for a metrics gauge.
    pub fn active_subscriptions(&self) -> usize {
        self.built().map_or(0, |engine| engine.active_subscriptions())
    }

    /// Counts groups of query subscriptions that share one run per change.
    pub fn shared_subscription_groups(&self) -> usize {
        self.built().map_or(0, |engine| engine.shared_subscription_groups())
    }

    /// Runs SQL through Toasty's raw SQL path (setup, seeding).
    pub async fn raw(&self, sql: &str) -> Result<u64, Error> {
        self.try_engine()?.raw(sql).await
    }
}
