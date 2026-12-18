//! A request: the caller's context and the abilities resolved for it.

use std::sync::Arc;

use toasty_core::schema::app::ModelId;

use crate::abilities::{Compiled, Ctx, RequestAbilities, Resolved};
use crate::meta::Meta;
use crate::Error;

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
    pub telemetry: Option<crate::telemetry::TelemetryConfig>,
    /// Tells AI callers apart, besides requests over MCP.
    pub ai_detect: Option<crate::AiDetect>,
}

/// One request against the engine. Host resolvers receive it to read and
/// write through the caller's abilities.
pub struct Session {
    pub(crate) inner: Arc<Inner>,
    pub ctx: Ctx,
    abilities: RequestAbilities,
    pub(crate) errors: Arc<std::sync::Mutex<crate::errors_ext::ErrorTrace>>,
    /// How the request arrived (`graphql`, `rest`, `websocket`, ...), for tracing.
    pub(crate) transport: &'static str,
    /// The span the request's work reports under.
    span: std::sync::Mutex<Option<u64>>,
}

impl Session {
    pub(crate) fn new(inner: Arc<Inner>, ctx: Ctx, transport: &'static str) -> Self {
        let ai = transport == "mcp" || inner.ai_detect.as_ref().is_some_and(|f| f(&ctx));
        let abilities = RequestAbilities::new(inner.abilities.clone(), ai);
        Self {
            inner,
            ctx,
            abilities,
            errors: Default::default(),
            transport,
            span: Default::default(),
        }
    }

    pub(crate) fn telemetry(&self) -> Option<&Arc<dyn crate::telemetry::Telemetry>> {
        self.inner.telemetry.as_ref().map(|t| &t.telemetry)
    }

    pub(crate) fn span(&self) -> Option<u64> {
        *self.span.lock().unwrap()
    }

    pub(crate) fn set_span(&self, span: Option<u64>) {
        *self.span.lock().unwrap() = span;
    }

    pub fn meta(&self) -> &Meta {
        &self.inner.meta
    }

    /// The caller is an AI (it came over MCP, or `is_ai` said so): what is
    /// hidden from AI is not shown.
    pub fn is_ai(&self) -> bool {
        self.abilities.ai()
    }

    /// The caller's abilities on `model` for `action`.
    pub async fn ability(&self, model: ModelId, action: &str) -> Result<Arc<Resolved>, Error> {
        let trace = self.telemetry().map(|t| (t, self.span()));
        self.abilities
            .get(&self.inner.meta, model, action, &self.ctx, trace)
            .await
    }

    /// Re-evaluates the caller's abilities on next use.
    pub fn refresh_abilities(&self) {
        self.abilities.refresh();
    }
}
