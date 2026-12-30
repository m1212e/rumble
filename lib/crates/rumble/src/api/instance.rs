//! The rumble instance: configured with abilities, objects and fields, then
//! served. The schema is built on the first request (or [`Rumble::build`]).

use std::sync::{Arc, Mutex, OnceLock};

use crate::engine::async_graphql::{Request, Response, ServerError};
use crate::engine::pubsub::ChangeKind;
use crate::engine::{Builder, Engine};
use futures_util::stream::BoxStream;

use crate::api::context::{ContextFn, unit_context};
use crate::api::{Ctx, Error, Json, Session, running};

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

struct Shared {
    /// The configuration until the schema is built.
    builder: Mutex<Option<Builder>>,

    engine: OnceLock<Result<Engine, Error>>,
    #[cfg_attr(not(feature = "tower"), allow(dead_code))]
    context: ContextFn,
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
    pub async fn execute(&self, session: Arc<Session>, request: impl Into<Request>) -> Response {
        match self.try_engine() {
            Ok(engine) => engine.execute(session, request).await,
            Err(e) => Response::from_errors(vec![ServerError::new(e.message(), None)]),
        }
    }

    /// Runs a GraphQL request that may be a subscription: one response per
    /// change.
    pub fn execute_stream(&self, session: Arc<Session>, request: impl Into<Request>) -> BoxStream<'static, Response> {
        self.engine().execute_stream(session, request)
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
        let (r, table) = (self.clone(), table.to_owned());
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
        let (r, table) = (self.clone(), table.to_owned());
        let keys: Vec<Json> = keys.into_iter().map(Into::into).collect();
        running::announce(move || {
            r.announce(
                |builder| builder.changed_rows(&table, kind, keys.clone()),
                |engine| engine.changed_rows(&table, kind, keys.clone()),
            );
        });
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
    fn built(&self) -> Option<&Engine> {
        self.0.engine.get()?.as_ref().ok()
    }

    /// Counts the running subscriptions, e.g. for a metrics gauge.
    pub fn active_subscriptions(&self) -> usize {
        self.built().map_or(0, Engine::active_subscriptions)
    }

    /// Counts groups of query subscriptions that share one run per change.
    pub fn shared_subscription_groups(&self) -> usize {
        self.built().map_or(0, Engine::shared_subscription_groups)
    }

    /// Runs SQL through Toasty's raw SQL path (setup, seeding).
    pub async fn raw(&self, sql: &str) -> Result<u64, Error> {
        self.try_engine()?.raw(sql).await
    }
}
