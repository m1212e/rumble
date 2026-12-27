//! A request: the caller's context and the abilities resolved for it.

use std::sync::Arc;

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use crate::Error;
use crate::abilities::{Caller, Compiled, Ctx, RequestAbilities, Resolved};
use crate::filter;
use crate::meta::Meta;

pub(crate) struct Inner {
    pub db: toasty::Db,
    pub meta: Arc<Meta>,
    pub abilities: Arc<Compiled>,
    pub default_limit: Option<i64>,
    pub read_action: String,

    /// Searchable columns per model.
    pub search: std::collections::HashMap<ModelId, Vec<usize>>,

    pub search_threshold: Option<f64>,
    pub search_ready: tokio::sync::OnceCell<()>,
    pub pubsub: crate::pubsub::PubSub,
    pub telemetry: crate::telemetry::TelemetryConfig,
    pub limits: crate::graphql::Limits,

    /// This instance's id (see [`crate::Builder::instance`]).
    pub instance: String,

    /// Tells AI callers apart, besides requests over MCP.
    pub ai_detect: Option<crate::AiDetect>,

    pub runtime: crate::Runtime,

    /// The window collecting changes into one query subscription run.
    pub debounce: Option<std::time::Duration>,

    /// Idle connections for transactions rumble opens.
    pub tx_connections: crate::tx::Idle,

    /// Transactions rumble may have open at once.
    pub tx_slots: Arc<tokio::sync::Semaphore>,

    /// Writes run in a transaction (see [`crate::Builder::atomic_writes`]).
    pub atomic_writes: bool,

    /// See [`crate::Builder::foreign_keys_decide`].
    pub foreign_keys_decide: bool,

    /// Collects equal planned reads into one statement.
    pub batcher: crate::batch::Batcher,
}

/// Builds the caller's context: for the request, and again for query
/// subscriptions that outlast it (see [`crate::Engine::session_refreshing`]).
pub type Refresh = Arc<dyn Fn() -> crate::BoxFuture<Result<Ctx, Error>> + Send + Sync>;

/// One request against the engine. Host resolvers receive it to read and
/// write through the caller's abilities.
pub struct Session {
    pub(crate) inner: Arc<Inner>,
    ctx: std::sync::RwLock<Ctx>,
    abilities: std::sync::RwLock<Arc<RequestAbilities>>,
    refresh: Option<Refresh>,
    pub(crate) errors: Arc<std::sync::Mutex<crate::errors_ext::ErrorTrace>>,

    /// How the request arrived (`graphql`, `rest`, `websocket`, ...), for tracing.
    pub(crate) transport: &'static str,

    /// What the request's results depend on, to share query subscription reads.
    touched: std::sync::Mutex<Touched>,

    /// The transaction this session runs in.
    pub(crate) tx: Option<Arc<crate::tx::TxState>>,
}

/// What a request's results depended on so far.
#[derive(Default, Clone)]
pub(crate) struct Touched {
    /// The abilities it resolved: `(model, action)`.
    pub abilities: std::collections::BTreeSet<(usize, String)>,

    /// Ran host code that sees the context (custom fields, app filters):
    /// its results may differ between callers with equal abilities.
    pub context_dependent: bool,
}

impl Session {
    pub(crate) fn new(inner: Arc<Inner>, ctx: Ctx, transport: &'static str, refresh: Option<Refresh>) -> Self {
        let abilities = Self::abilities_for(&inner, &ctx, transport);

        Self {
            inner,
            ctx: std::sync::RwLock::new(ctx),
            abilities: std::sync::RwLock::new(abilities),
            refresh,
            errors: Default::default(),
            transport,
            touched: Default::default(),
            tx: None,
        }
    }

    /// The same session for a caller who is (or is not) an AI, whatever
    /// its transport says: a shared query subscription runs for its members.
    pub(crate) fn with_ai(self, ai: bool) -> Self {
        *self.abilities.write().unwrap() = Arc::new(RequestAbilities::new(self.inner.abilities.clone(), ai));
        self
    }

    /// This session's caller inside a transaction.
    pub(crate) fn in_transaction(&self, tx: Arc<crate::tx::TxState>) -> Self {
        Self {
            inner: self.inner.clone(),
            ctx: std::sync::RwLock::new(self.ctx()),
            abilities: std::sync::RwLock::new(self.current_abilities()),
            refresh: None,
            errors: self.errors.clone(),
            transport: self.transport,
            touched: Default::default(),
            tx: Some(tx),
        }
    }

    /// Where this session's statements run: its transaction, or the pool.
    pub(crate) fn db(&self) -> toasty::Db {
        match &self.tx {
            Some(tx) => tx.db.clone(),
            None => self.inner.db.clone(),
        }
    }

    /// Announces a change now, or when the transaction commits.
    pub(crate) fn announce(&self, change: crate::pubsub::Change) {
        match &self.tx {
            Some(tx) => tx.pending.lock().unwrap().push(change),
            None => self.inner.pubsub.publish(change),
        }
    }

    fn abilities_for(inner: &Arc<Inner>, ctx: &Ctx, transport: &str) -> Arc<RequestAbilities> {
        let ai = transport == "mcp" || inner.ai_detect.as_ref().is_some_and(|f| f(ctx));
        Arc::new(RequestAbilities::new(inner.abilities.clone(), ai))
    }

    /// The caller's context.
    pub fn ctx(&self) -> Ctx {
        self.ctx.read().unwrap().clone()
    }

    fn current_abilities(&self) -> Arc<RequestAbilities> {
        self.abilities.read().unwrap().clone()
    }

    /// Before a query subscription runs again: builds the context again when the
    /// session can, and resolves the abilities afresh either way. Fails
    /// when the context can't be built any more (e.g. a revoked token).
    pub(crate) async fn renew(&self) -> Result<(), Error> {
        if let Some(refresh) = &self.refresh {
            let ctx = refresh().await?;
            *self.abilities.write().unwrap() = Self::abilities_for(&self.inner, &ctx, self.transport);
            *self.ctx.write().unwrap() = ctx;
        } else {
            self.refresh_abilities();
        }

        Ok(())
    }

    pub fn meta(&self) -> &Meta {
        &self.inner.meta
    }

    /// The caller is an AI (it came over MCP, or `is_ai` said so): what is
    /// hidden from AI is not shown.
    pub fn is_ai(&self) -> bool {
        self.current_abilities().ai()
    }

    /// Who asks, for rules, filters and guards.
    pub(crate) fn caller(&self) -> Caller {
        Caller { ctx: self.ctx(), is_ai: self.is_ai() }
    }

    /// The caller's abilities on `model` for `action`.
    pub async fn ability(&self, model: ModelId, action: &str) -> Result<Arc<Resolved>, Error> {
        self.touched.lock().unwrap().abilities.insert((model.0, action.to_owned()));

        let ctx = self.ctx();
        self.current_abilities().get(&self.inner.meta, model, action, &ctx).await
    }

    /// The rows of `model` the caller may `action`, as a filter for a statement
    /// of the host's own. Column masks and application filters are not part
    /// of it.
    pub async fn row_filter(&self, model: ModelId, action: &str) -> Result<Expr, Error> {
        let ability = self.ability(model, action).await?;
        if ability.blocked {
            return Ok(filter::never());
        }

        Ok(filter::filter_for_toasty(self.meta(), self.inner.db.schema(), model, ability.filter.clone()))
    }

    /// Marks the results as depending on host code that sees the context.
    pub(crate) fn context_dependent(&self) {
        self.touched.lock().unwrap().context_dependent = true;
    }

    pub(crate) fn touched(&self) -> Touched {
        self.touched.lock().unwrap().clone()
    }

    /// A key equal for callers whose results so far can't differ: the same
    /// resolved abilities on everything read, and the same AI flag. `None`
    /// when host code saw the context.
    pub(crate) async fn fingerprint(&self) -> Option<String> {
        let touched = self.touched();
        if touched.context_dependent {
            return None;
        }

        self.fingerprint_of(&touched.abilities).await
    }

    /// The key of [`Session::fingerprint`] over the abilities another
    /// session resolved (`(model, action)`), resolved for this caller.
    pub(crate) async fn fingerprint_of(
        &self,
        abilities: &std::collections::BTreeSet<(usize, String)>,
    ) -> Option<String> {
        use std::fmt::Write;

        let mut key = format!("ai={};", self.is_ai());
        for (model, action) in abilities {
            let id = ModelId(*model);
            if self.inner.abilities.has_app_filter(id, action) {
                return None;
            }

            let resolved = self.ability(id, action).await.ok()?;
            let _ = write!(key, "{model}:{action}={:?};", resolved);
        }

        Some(key)
    }

    /// Re-evaluates the caller's abilities on next use.
    pub fn refresh_abilities(&self) {
        self.current_abilities().refresh();
    }
}
