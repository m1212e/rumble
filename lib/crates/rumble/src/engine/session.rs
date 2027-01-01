//! A request: the caller's context and the abilities resolved for it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use crate::engine::abilities::{Caller, ColumnAccess, Ctx, RequestAbilities, Resolved};
use crate::engine::answer_size::AnswerSize;
use crate::engine::errors_ext::ErrorTrace;
use crate::engine::filter;
use crate::engine::loader::Row;
use crate::engine::meta::Meta;
use crate::engine::shared::Shared;
use crate::engine::{Engine, Error};

/// Builds the caller's context: for the request, and again for query
/// subscriptions that outlast it (see [`crate::engine::Engine::session_refreshing`]).
pub type Refresh = Arc<dyn Fn() -> crate::engine::BoxFuture<Result<Ctx, Error>> + Send + Sync>;

/// The way a request came in. All of them run the same GraphQL schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// The host's own code, without a request.
    Direct,

    /// GraphQL over HTTP.
    GraphQl,

    Rest,

    /// An AI agent: what is hidden from AI is not shown.
    Mcp,

    WebSocket,

    /// Server-sent events.
    Sse,

    Webhook,

    /// The common run of equal query subscriptions.
    Shared,
}

impl Transport {
    /// Whether rumble writes the documents of this transport itself.
    pub(crate) fn selects_itself(self) -> bool {
        matches!(self, Self::Rest | Self::Mcp | Self::Webhook)
    }

    /// Its name in traces (`rumble.transport`).
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::GraphQl => "graphql",
            Self::Rest => "rest",
            Self::Mcp => "mcp",
            Self::WebSocket => "websocket",
            Self::Sse => "sse",
            Self::Webhook => "webhook",
            Self::Shared => "shared",
        }
    }
}

/// One request against the engine. Host resolvers receive it to read and
/// write through the caller's abilities.
pub struct Session {
    /// The database, models and limits, which every session uses.
    pub(crate) shared: Arc<Shared>,

    /// The engine that made it. Another may have taken its place since.
    engine: Engine,

    /// Who asks. Subscriptions renew it before each run.
    identity: RwLock<Identity>,

    /// Builds the context again; with `None` it stays the same.
    refresh: Option<Refresh>,

    /// Each call of the host asks who the caller is by then (see
    /// [`for_source`](Self::for_source)).
    stays_current: bool,

    /// The fields that failed, to complete the errors of the response.
    pub(crate) errors: Arc<Mutex<ErrorTrace>>,

    /// How large the answer is so far. Shared with its transactions.
    pub(crate) answer: Arc<AnswerSize>,

    /// How the request came in.
    pub(crate) transport: Transport,

    /// What the results depend on, to share the runs of subscriptions.
    touched: Mutex<Touched>,

    /// The models read since [`take_reads`](Self::take_reads), with those
    /// that relations and filters led to.
    reads: Mutex<HashSet<ModelId>>,

    /// The changes this instance knew of when a query subscription last
    /// began to read (see [`crate::engine::pubsub::PubSub::known`]).
    pub(crate) as_of: AtomicU64,

    /// The rows the request deleted, as the caller could read them: a mutation
    /// may answer with them. Shared with its transactions.
    deleted: Deleted,

    /// The transaction this session runs in.
    pub(crate) tx: Option<Arc<crate::engine::tx::TxState>>,
}

/// The caller's context and the abilities that follow from it. They are
/// replaced together, so abilities never meet the context of another run.
#[derive(Clone)]
struct Identity {
    ctx: Ctx,

    /// Each is resolved when first asked for.
    abilities: Arc<RequestAbilities>,
}

impl Identity {
    fn new(engine: &Engine, ctx: Ctx, transport: Transport) -> Self {
        let is_ai = engine.is_ai(&ctx, transport);
        Self { ctx, abilities: Arc::new(RequestAbilities::new(engine.shared.abilities.clone(), is_ai)) }
    }
}

/// Deleted rows by model and key.
type Deleted = Arc<Mutex<HashMap<(ModelId, String), Arc<Row>>>>;

/// What a request's results depended on so far.
#[derive(Default, Clone)]
pub(crate) struct Touched {
    pub abilities: UsedAbilities,

    /// Ran host code that sees the context (custom fields, app filters):
    /// its results may differ between callers with equal abilities.
    pub context_dependent: bool,
}

/// The abilities a request resolved, as model and action. Their order is
/// fixed, so callers with equal abilities get equal fingerprints.
#[derive(Default, Clone)]
pub(crate) struct UsedAbilities(BTreeSet<(usize, String)>);

impl UsedAbilities {
    fn insert(&mut self, model: ModelId, action: &str) {
        // a `ModelId` has no order of its own
        self.0.insert((model.0, action.to_owned()));
    }

    fn iter(&self) -> impl Iterator<Item = (ModelId, &str)> {
        self.0.iter().map(|(model, action)| (ModelId(*model), action.as_str()))
    }
}

impl Session {
    pub(crate) fn new(mut engine: Engine, ctx: Ctx, transport: Transport, refresh: Option<Refresh>) -> Self {
        let shared = engine.shared.clone();
        let identity = Identity::new(&engine, ctx, transport);
        // only for this request: the engine of a session may make others
        if let Some(known) = engine.known.take()
            && known.is_of(&identity.ctx, identity.abilities.is_ai())
        {
            identity.abilities.know(known.granted);
        }

        Self {
            answer: Arc::new(AnswerSize::new(shared.limits.max_response_bytes)),
            shared,
            engine,
            identity: RwLock::new(identity),
            refresh,
            stays_current: false,
            errors: Arc::new(Mutex::new(ErrorTrace::new(transport.selects_itself()))),
            transport,
            touched: Default::default(),
            reads: Default::default(),
            as_of: Default::default(),
            deleted: Default::default(),
            tx: None,
        }
    }

    /// The engine whose models and abilities it uses.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The same request on another engine of the instance, before anything ran.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn on(&self, engine: Engine) -> Arc<Self> {
        Arc::new(Self::new(engine, self.ctx(), self.transport, self.refresh.clone()))
    }

    /// The session of a shared query subscription, which goes on where this one
    /// is: with the same caller and what the results depend on so far, but
    /// without a refresh.
    pub(crate) fn to_share(&self) -> Self {
        let Identity { ctx, abilities } = self.identity();
        let errors = ErrorTrace::new(self.errors.lock().unwrap().leaves_out);

        Self {
            shared: self.shared.clone(),
            engine: self.engine.clone(),
            identity: RwLock::new(Identity { ctx, abilities: Arc::new(abilities.copied()) }),
            refresh: None,
            stays_current: false,
            errors: Arc::new(Mutex::new(errors)),
            answer: Arc::new(AnswerSize::new(self.answer.most)),
            transport: Transport::Shared,
            touched: Mutex::new(self.touched()),
            reads: Mutex::new(self.reads.lock().unwrap().clone()),
            as_of: AtomicU64::new(self.as_of.load(Ordering::SeqCst)),
            deleted: Default::default(),
            tx: None,
        }
    }

    /// This session's caller inside a transaction.
    pub(crate) fn in_transaction(&self, tx: Arc<crate::engine::tx::TxState>) -> Self {
        Self {
            shared: self.shared.clone(),
            engine: self.engine.clone(),
            identity: RwLock::new(self.identity()),
            refresh: None,
            stays_current: false,
            errors: self.errors.clone(),
            answer: self.answer.clone(),
            transport: self.transport,
            touched: Default::default(),
            reads: Default::default(),
            as_of: Default::default(),
            deleted: self.deleted.clone(),
            tx: Some(tx),
        }
    }

    /// The session for the source of a subscription field. It may wait for hours
    /// before it reads for its next event, so each of its calls goes by the
    /// rights the caller has by then.
    pub(crate) fn for_source(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            engine: self.engine.clone(),
            identity: RwLock::new(self.identity()),
            refresh: self.refresh.clone(),
            stays_current: true,
            errors: self.errors.clone(),
            answer: self.answer.clone(),
            transport: self.transport,
            touched: Default::default(),
            reads: Default::default(),
            as_of: Default::default(),
            deleted: self.deleted.clone(),
            tx: None,
        }
    }

    /// Comes before what the host asks of its session, and before a transaction
    /// takes a connection: the context may need one.
    pub async fn keep_current(&self) -> Result<(), Error> {
        if self.stays_current { self.renew().await } else { Ok(()) }
    }

    /// See [`crate::engine::Builder::default_limit`].
    pub(crate) fn default_limit(&self) -> Option<i64> {
        self.shared.abilities.default_limit
    }

    /// Where this session's statements run: its transaction, or the pool.
    pub(crate) async fn db(&self) -> Result<Box<dyn toasty::Executor>, Error> {
        match &self.tx {
            Some(tx) => Ok(Box::new(tx.db.clone())),
            None => self.shared.executor().await,
        }
    }

    /// Announces a change now, or when the transaction commits.
    pub(crate) fn announce(&self, change: crate::engine::pubsub::Change) {
        match &self.tx {
            Some(tx) => tx.pending.lock().unwrap().push(change),
            None => self.shared.publish(change),
        }
    }

    fn identity(&self) -> Identity {
        self.identity.read().unwrap().clone()
    }

    /// The caller's context.
    pub fn ctx(&self) -> Ctx {
        self.identity().ctx
    }

    /// Before a query subscription runs again: builds the context again when the
    /// session can, and resolves the abilities afresh either way. Fails
    /// when the context can't be built any more (e.g. a revoked token).
    pub(crate) async fn renew(&self) -> Result<(), Error> {
        if let Some(refresh) = &self.refresh {
            let ctx = refresh().await?;
            *self.identity.write().unwrap() = Identity::new(&self.engine, ctx, self.transport);
        } else {
            self.refresh_abilities();
        }

        let Identity { ctx, abilities } = self.identity();
        abilities.check_joint(&ctx).await
    }

    pub fn meta(&self) -> &Meta {
        &self.shared.meta
    }

    /// [`meta`](Self::meta) for what outlives this session.
    pub fn shared_meta(&self) -> Arc<Meta> {
        self.shared.meta.clone()
    }

    /// The caller is an AI (it came over MCP, or `is_ai` said so): what is
    /// hidden from AI is not shown.
    pub fn is_ai(&self) -> bool {
        self.identity().abilities.is_ai()
    }

    /// Who asks, for rules, filters and guards.
    pub(crate) fn caller(&self) -> Caller {
        let Identity { ctx, abilities } = self.identity();
        Caller { ctx, is_ai: abilities.is_ai() }
    }

    /// The caller's abilities on `model` for `action`.
    pub async fn ability(&self, model: ModelId, action: &str) -> Result<Arc<Resolved>, Error> {
        self.touched.lock().unwrap().abilities.insert(model, action);

        let Identity { ctx, abilities } = self.identity();
        abilities.get(&self.shared.meta, model, action, &ctx).await
    }

    /// The rows of `model` the caller may `action`, as a filter for a statement
    /// of the host's own. Column masks and application filters are not part
    /// of it.
    pub async fn row_filter(&self, model: ModelId, action: &str) -> Result<Expr, Error> {
        self.keep_current().await?;
        self.note_reads([model]);

        let ability = self.ability(model, action).await?;
        if ability.blocked {
            return Ok(filter::never());
        }

        Ok(filter::filter_for_toasty(self.meta(), self.shared.db.schema(), model, ability.filter.clone()))
    }

    pub(crate) fn remember_deleted(&self, rows: &[Arc<Row>]) {
        let mut deleted = self.deleted.lock().unwrap();
        for row in rows {
            let key = row.hkey(&self.meta().model(row.model).primary_key);
            deleted.insert((row.model, key), row.clone());
        }
    }

    /// A row the request deleted, by its key (see [`crate::engine::loader::hkey`]).
    pub(crate) fn deleted(&self, model: ModelId, key: &str) -> Option<Row> {
        self.deleted.lock().unwrap().get(&(model, key.to_owned())).map(|row| (**row).clone())
    }

    pub(crate) fn note_reads(&self, models: impl IntoIterator<Item = ModelId>) {
        self.reads.lock().unwrap().extend(models);
    }

    /// The models read since the last call.
    pub(crate) fn take_reads(&self) -> HashSet<ModelId> {
        std::mem::take(&mut self.reads.lock().unwrap())
    }

    /// Adds the models whose rows decided what the abilities used so far
    /// granted on the models that `matter`.
    pub(crate) async fn models_of_rules(&self, matter: impl Fn(ModelId) -> bool, into: &mut HashSet<ModelId>) {
        for (model, action) in self.touched().abilities.iter().filter(|(model, _)| matter(*model)) {
            // the run reported a rule that fails
            let Ok(ability) = self.ability(model, action).await else { continue };
            filter::models_read(self.meta(), model, &ability.filter, into);

            if let ColumnAccess::Masked(mask) = &ability.columns {
                mask.groups.iter().for_each(|group| filter::models_read(self.meta(), model, &group.rows, into));
            }
        }
    }

    /// Marks the results as depending on host code that sees the context.
    pub(crate) fn mark_context_dependent(&self) {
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
    /// session resolved, resolved for this caller.
    pub(crate) async fn fingerprint_of(&self, abilities: &UsedAbilities) -> Option<String> {
        use std::fmt::Write;

        let mut key = format!("ai={};", self.is_ai());
        for (model, action) in abilities.iter() {
            if self.shared.filters_reads(model, action) {
                return None;
            }

            let resolved = self.ability(model, action).await.ok()?;
            let _ = write!(key, "{}:{action}={resolved:?};", model.0);
        }

        Some(key)
    }

    /// Re-evaluates the caller's abilities on next use.
    pub fn refresh_abilities(&self) {
        self.identity().abilities.refresh();
    }
}
