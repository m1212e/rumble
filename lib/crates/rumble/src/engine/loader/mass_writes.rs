//! Writes that answer with the number of their rows. Where Postgres can check
//! them, no row comes to the engine.

use toasty_core::schema::app::ModelId;

use super::write::{Allowed, NewValues, keys_of};
use super::{Delete, ListArgs, Update};
use crate::engine::Error;
use crate::engine::plan::{MassUpdate, PlanError};
use crate::engine::pubsub::{Change, ChangeKind};
use crate::engine::session::Session;

/// How many rows a write may load before the log tells of a cheaper way.
const MANY_ROWS: usize = 10_000;

impl Session {
    /// Like [`update_rows`](Self::update_rows), but tells only how many rows
    /// there were, and query subscriptions only that rows of the model changed.
    /// With app level filters, columns granted on some rows only and rules that
    /// read the updated table again, the rows are loaded nevertheless.
    pub async fn update_count(&self, model: ModelId, update: Update<'_>) -> Result<u64, Error> {
        self.updating(model, update, |s, rows, write, values| {
            Box::pin(async move {
                match s.update_unseen(&rows, write, values).await {
                    Err(PlanError::Unsupported(why)) => {
                        tracing::debug!(why, "the rows of a mass update are loaded");
                        s.update_seen(rows, write, values).await
                    }
                    Err(PlanError::Failed(e)) => Err(e),
                    Ok(count) => Ok(count),
                }
            })
        })
        .await
    }

    /// Updates rows without loading them.
    async fn update_unseen(&self, rows: &ListArgs, write: &Allowed, values: &NewValues) -> Result<u64, PlanError> {
        if !self.is_unseen(rows, write) || !values.partly_granted.is_empty() || values.assignments.is_empty() {
            return Err(PlanError::Unsupported("an update that has to know its rows".into()));
        }

        let (model, ability) = (write.model.id, &write.ability);
        let update = MassUpdate {
            model,
            rows: ability.narrow(rows.filter.clone()),
            rule: &ability.filter,
            set: &values.assignments,
        };

        let updated = self.update_at_once(update).await?;
        if let Some(key) = updated.lost {
            return Err(PlanError::Failed(self.refuse_lost(write, values, &[key]).await));
        }

        if updated.rows > 0 {
            self.announce(Change::any(&write.model.name));
        }

        Ok(updated.rows)
    }

    async fn update_seen(&self, rows: ListArgs, write: &Allowed, values: &NewValues) -> Result<u64, Error> {
        let keys = keys_of(&self.targets(rows, write).await?, &write.model.primary_key);
        if !keys.is_empty() && !values.assignments.is_empty() {
            self.update_keys(write, values, &keys).await?;
            self.changed(write.model.id, ChangeKind::Update, &keys);
        }

        Ok(keys.len() as u64)
    }

    /// Like [`delete_rows`](Self::delete_rows), but tells only how many rows
    /// there were, and query subscriptions only that rows of the model are gone.
    /// With app level filters, the rows are loaded nevertheless.
    pub async fn delete_count(&self, model: ModelId, delete: Delete<'_>) -> Result<u64, Error> {
        self.deleting(model, delete, |s, rows, write| {
            Box::pin(async move {
                let m = &write.model;
                if s.is_unseen(&rows, write) {
                    let count = s.delete_matching(m.id, write.ability.narrow(rows.filter)).await?;
                    if count > 0 {
                        s.announce_deleted(m.id).await;
                    }

                    return Ok(count);
                }

                let keys = keys_of(&s.targets(rows, write).await?, &m.primary_key);
                if !keys.is_empty() {
                    s.delete_keys(write, &keys).await?;
                }

                Ok(keys.len() as u64)
            })
        })
        .await
    }

    /// Announces that any rows of `model` are gone, and what changed along.
    async fn announce_deleted(&self, model: ModelId) {
        let along = match self.shared.pubsub.has_listeners() {
            true => self.shared.followers().await.and_then(|followers| followers.get(&model)),
            false => None,
        };

        for model in [&model].into_iter().chain(along.into_iter().flatten()) {
            self.announce(Change::any(&self.meta().model(*model).name));
        }
    }

    /// Whether SQL alone can tell the rows a write goes to.
    fn is_unseen(&self, rows: &ListArgs, write: &Allowed) -> bool {
        let is_page = !rows.order.is_empty() || rows.limit.is_some() || rows.offset.is_some();
        !is_page && !self.shared.abilities.has_app_filter(write.model.id, &write.action)
    }

    /// Tells, once, of a write that loads more rows than its caller can want.
    pub(super) fn note_loaded(&self, rows: usize, write: &Allowed) {
        let (table, action) = (&write.model.name, &write.action);
        if rows > MANY_ROWS && self.shared.warnings.is_new(format!("{action} {table}")) {
            self.shared.warnings.say(&format!(
                "`{action}` on `{table}` loaded {rows} rows to answer with them: `returning: false` (Rust: \
                 `update_count`, `delete_count`) only counts them, which takes less time and memory"
            ));
        }
    }
}
