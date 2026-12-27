//! A request: the caller's context and the abilities resolved for it.

use std::sync::Arc;

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use crate::Error;
use crate::abilities::{Caller, Ctx, RequestAbilities, Resolved};
use crate::filter;
use crate::meta::Meta;
use crate::shared::Shared;

/// Builds the caller's context: for the request, and again for query
/// subscriptions that outlast it (see [`crate::Engine::session_refreshing`]).
pub type Refresh = Arc<dyn Fn() -> crate::BoxFuture<Result<Ctx, Error>> + Send + Sync>;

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
    pub(crate) shared: Arc<Shared>,
    ctx: std::sync::RwLock<Ctx>,
    abilities: std::sync::RwLock<Arc<RequestAbilities>>,
    refresh: Option<Refresh>,
    pub(crate) errors: Arc<std::sync::Mutex<crate::errors_ext::ErrorTrace>>,

    pub(crate) transport: Transport,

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
    pub(crate) fn new(shared: Arc<Shared>, ctx: Ctx, transport: Transport, refresh: Option<Refresh>) -> Self {
        let abilities = Self::abilities_for(&shared, &ctx, transport);

        Self {
            shared,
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
        *self.abilities.write().unwrap() = Arc::new(RequestAbilities::new(self.shared.abilities.clone(), ai));
        self
    }

    /// This session's caller inside a transaction.
    pub(crate) fn in_transaction(&self, tx: Arc<crate::tx::TxState>) -> Self {
        Self {
            shared: self.shared.clone(),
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
            None => self.shared.db.clone(),
        }
    }

    /// Announces a change now, or when the transaction commits.
    pub(crate) fn announce(&self, change: crate::pubsub::Change) {
        match &self.tx {
            Some(tx) => tx.pending.lock().unwrap().push(change),
            None => self.shared.pubsub.publish(change),
        }
    }

    fn abilities_for(shared: &Arc<Shared>, ctx: &Ctx, transport: Transport) -> Arc<RequestAbilities> {
        let ai = transport == Transport::Mcp || shared.ai_detect.as_ref().is_some_and(|f| f(ctx));
        Arc::new(RequestAbilities::new(shared.abilities.clone(), ai))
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
            *self.abilities.write().unwrap() = Self::abilities_for(&self.shared, &ctx, self.transport);
            *self.ctx.write().unwrap() = ctx;
        } else {
            self.refresh_abilities();
        }

        Ok(())
    }

    pub fn meta(&self) -> &Meta {
        &self.shared.meta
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
        self.current_abilities().get(&self.shared.meta, model, action, &ctx).await
    }

    /// The rows of `model` the caller may `action`, as a filter for a statement
    /// of the host's own. Column masks and application filters are not part
    /// of it.
    pub async fn row_filter(&self, model: ModelId, action: &str) -> Result<Expr, Error> {
        let ability = self.ability(model, action).await?;
        if ability.blocked {
            return Ok(filter::never());
        }

        Ok(filter::filter_for_toasty(self.meta(), self.shared.db.schema(), model, ability.filter.clone()))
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
            if self.shared.abilities.has_app_filter(id, action) {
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
