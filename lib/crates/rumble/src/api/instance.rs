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
use crate::api::{SchemaRefresh, TableGrant, runtime_schema, runtime_schema::Runtime};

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

    #[cfg(feature = "runtime-schema")]
    runtime: Option<Runtime>,

    #[cfg_attr(not(feature = "tower"), allow(dead_code))]
    context: ContextFn,
}

impl Shared {
    fn new(builder: Builder, context: Option<ContextFn>) -> Self {
        Self {
            builder: Mutex::new(Some(builder)),
            engine: RwLock::default(),
            #[cfg(feature = "runtime-schema")]
            runtime: None,
            context: context.unwrap_or_else(unit_context),
        }
    }

    /// The engine, if it is built.
    pub(crate) fn current(&self) -> Option<Engine> {
        self.engine.read().unwrap_or_else(|e| e.into_inner()).as_ref()?.as_ref().ok().cloned()
    }

    fn engine(self: &Arc<Self>) -> Result<Engine, Error> {
        if let Some(built) = &*self.engine.read().unwrap_or_else(|e| e.into_inner()) {
            return built.clone();
        }

        let mut engine = self.engine.write().unwrap_or_else(|e| e.into_inner());
        let build = || {
            let builder = self.builder.lock().unwrap_or_else(|e| e.into_inner()).take();
            builder.ok_or_else(|| Error::internal("rumble: the schema is being built")).and_then(|b| self.finish(b))
        };

        engine.get_or_insert_with(build).clone()
    }

    #[cfg(feature = "runtime-schema")]
    fn finish(self: &Arc<Self>, builder: Builder) -> Result<Engine, Error> {
        match &self.runtime {
            Some(runtime) => runtime.base(builder, self),
            None => builder.finish(),
        }
    }

    #[cfg(not(feature = "runtime-schema"))]
    fn finish(self: &Arc<Self>, builder: Builder) -> Result<Engine, Error> {
        builder.finish()
    }
}

#[cfg(feature = "runtime-schema")]
impl Shared {
    /// The tables made at runtime.
    pub(crate) fn runtime(&self) -> Result<&Runtime, Error> {
        self.runtime.as_ref().ok_or_else(|| Error::new("there is no runtime schema"))
    }
}

#[cfg(feature = "runtime-schema")]
impl Rumble {
    /// Serves the tables of `runtime` besides the models, and follows their changes.
    pub(crate) async fn with_runtime(runtime: Runtime, context: Option<ContextFn>) -> Result<Self, Error> {
        let builder = runtime.start().await?;
        let shared = Arc::new(Shared { runtime: Some(runtime), ..Shared::new(builder, context) });
        tokio::spawn(runtime_schema::watch(Arc::downgrade(&shared)));
        Ok(Self(shared))
    }

    /// Call it after a table of the runtime schema was created, changed or deleted,
    /// once that is committed, with the names of these tables in the database. The
    /// next request can use them. Other instances look at them as well, when the app
    /// has a `pubsub`.
    ///
    /// ```ignore
    /// r.refresh_tables(["sales_q1"]).await?;
    /// ```
    ///
    /// It takes a few milliseconds, however many tables there are.
    pub async fn refresh_tables<S: Into<String>>(
        &self,
        tables: impl IntoIterator<Item = S>,
    ) -> Result<SchemaRefresh, Error> {
        self.refresh(Some(tables.into_iter().map(Into::into).collect())).await
    }

    /// Like [`refresh_tables`](Self::refresh_tables) when you don't know which ones
    /// changed: looks at all of them.
    pub async fn refresh_schema(&self) -> Result<SchemaRefresh, Error> {
        self.refresh(None).await
    }

    async fn refresh(&self, names: Option<Vec<String>>) -> Result<SchemaRefresh, Error> {
        let runtime = self.0.runtime()?;
        let (early, late) = (names.clone(), names.clone());
        self.announce(|builder| builder.runtime_tables_changed(early), |engine| engine.runtime_tables_changed(late));
        runtime.refresh(names.as_deref()).await
    }

    /// What is wrong with a grant: the table, one of its columns or the kind of a
    /// value doesn't exist there. Call it before you store one, as a wrong one fails
    /// every read of its table.
    ///
    /// ```ignore
    /// r.check_grant(&TableGrant::read("sales_q1").columns(["id", "title"])).await?;
    /// ```
    pub async fn check_grant(&self, grant: &TableGrant) -> Result<(), Error> {
        self.try_engine()?;
        self.0.runtime()?.check(&self.0, grant.clone()).await
    }

    /// How many tables made at runtime it knows, and how many small APIs it keeps
    /// for requests that need some of them, e.g. for a metrics gauge.
    pub fn runtime_tables(&self) -> (usize, usize) {
        self.0.runtime().map_or((0, 0), Runtime::sizes)
    }

    /// [`sdl`](Self::sdl) with these tables made at runtime, by their names in the
    /// API. It is for the app: no rule is asked who may read them.
    pub async fn sdl_with<S: Into<String>>(&self, tables: impl IntoIterator<Item = S>) -> Result<String, Error> {
        let names = tables.into_iter().map(Into::into).collect();
        let (runtime, _) = (self.0.runtime()?, self.try_engine()?);
        Ok(runtime.engine_with(&self.0, &names).await?.sdl())
    }
}

/// The engine for a request. Those with tables made at runtime are only built
/// when one asks for them, and has a caller who may read them.
impl Rumble {
    #[cfg(feature = "runtime-schema")]
    async fn engine_for_operation(&self, request: &mut Request, caller: &Caller) -> Result<Engine, Error> {
        let base = self.try_engine()?;
        let Ok(runtime) = self.0.runtime() else { return Ok(base) };
        let names = runtime_schema::in_operation(&base, request);
        Ok(runtime.engine(&self.0, &names, caller).await?.unwrap_or(base))
    }

    #[cfg(not(feature = "runtime-schema"))]
    async fn engine_for_operation(&self, _: &mut Request, _: &Caller) -> Result<Engine, Error> {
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
        let Some(runtime) = self.0.runtime().ok().filter(|_| base.asks_for_context(request)) else {
            return Ok((base, None));
        };

        let names = runtime_schema::in_http(&base, request);
        if !runtime.concerns(&names) {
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
        let engine = runtime.engine(&self.0, &names, &caller).await?;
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
            let (r, mut request) = (r.clone(), Request::new(&request.query).variables(request.variables.clone()));
            Box::pin(async move {
                let is_ai = r.try_engine()?.is_ai(&ctx, crate::engine::Transport::WebSocket);
                r.engine_for_operation(&mut request, &Caller { ctx, is_ai }).await
            })
        })
    }

    /// `session` on the engine its `request` needs.
    async fn session_for(&self, session: Arc<Session>, request: &mut Request) -> Result<Arc<Session>, Error> {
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
        Self(Arc::new(Shared::new(builder, context)))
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
        let mut request = request.into();
        match self.session_for(session, &mut request).await {
            Ok(session) => session.engine().clone().execute(session, request).await,
            Err(e) => self.refused(&e),
        }
    }

    /// Runs a GraphQL request that may be a subscription: one response per
    /// change.
    pub fn execute_stream(&self, session: Arc<Session>, request: impl Into<Request>) -> BoxStream<'static, Response> {
        let (r, mut request) = (self.clone(), request.into());
        let responses = async move {
            match r.session_for(session, &mut request).await {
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
        if let Some(name) = self.0.runtime().ok().and_then(|runtime| runtime.name_of(table)) {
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
