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
}

/// One request against the engine. Host resolvers receive it to read and
/// write through the caller's abilities.
pub struct Session {
    pub(crate) inner: Arc<Inner>,
    pub ctx: Ctx,
    abilities: RequestAbilities,
    pub(crate) errors: Arc<std::sync::Mutex<crate::errors_ext::ErrorTrace>>,
}

impl Session {
    pub(crate) fn new(inner: Arc<Inner>, ctx: Ctx) -> Self {
        let abilities = RequestAbilities::new(inner.abilities.clone());
        Self {
            inner,
            ctx,
            abilities,
            errors: Default::default(),
        }
    }

    pub fn meta(&self) -> &Meta {
        &self.inner.meta
    }

    /// The caller's abilities on `model` for `action`.
    pub async fn ability(&self, model: ModelId, action: &str) -> Result<Arc<Resolved>, Error> {
        self.abilities
            .get(&self.inner.meta, model, action, &self.ctx)
            .await
    }

    /// Re-evaluates the caller's abilities on next use.
    pub fn refresh_abilities(&self) {
        self.abilities.refresh();
    }
}
