//! Rows that Postgres changes when rows they point at are deleted
//! (`ON DELETE CASCADE`, `SET NULL`, `SET DEFAULT`): subscriptions have to hear
//! of them, too.

use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use toasty_core::schema::app::ModelId;

use crate::engine::Error;
use crate::engine::pubsub::{Change, ChangeKind};
use crate::engine::shared::Shared;
use crate::engine::sql_bridge::{split_table_name, unescaped};
use crate::engine::text_rows;

/// A table as the connection sees it.
#[derive(Deserialize)]
pub(crate) struct Table {
    schema: String,
    pub name: String,

    /// On the search path: found without its schema.
    visible: bool,
}

/// Which tables change with a delete: those that point at the rows and, where
/// that deletes rows as well, the ones that point at those.
const FOLLOWERS: &str = "
    with recursive keys as (
        select confrelid as source, conrelid as target, confdeltype = 'c' as deletes
        from pg_constraint where contype = 'f' and confdeltype in ('c', 'n', 'd')),
    changed as (
        select * from keys
        union
        select changed.source, keys.target, keys.deletes
        from changed join keys on changed.deletes and keys.source = changed.target),
    tables as (
        select c.oid, jsonb_build_object(
            'schema', nspname, 'name', relname, 'visible', pg_table_is_visible(c.oid)) as described
        from pg_class c join pg_namespace n on n.oid = c.relnamespace)
    select coalesce(jsonb_agg(distinct jsonb_build_array(s.described, t.described)), '[]')::text
    from changed join tables s on s.oid = source join tables t on t.oid = target
    where $1::text is not null";

/// The models whose rows may change with a delete, by the model deleted from.
pub(crate) type Followers = HashMap<ModelId, Vec<ModelId>>;

impl Shared {
    /// Announces a change made by this instance, and after a delete the rows
    /// that changed along.
    pub(crate) fn publish(self: &Arc<Self>, change: Change) {
        let deleted = matches!(change.rows, Some((ChangeKind::Delete, _)));
        let model = self.meta.by_name(&change.model).ok().map(|m| m.id);
        self.pubsub.publish(change);

        let Some(model) = model.filter(|_| deleted && self.pubsub.has_listeners()) else { return };
        match self.followers.get() {
            Some(followers) => self.publish_followers(followers, model),
            None => {
                let shared = self.clone();
                self.runtime.spawn(async move {
                    if let Some(followers) = shared.followers().await {
                        shared.publish_followers(followers, model);
                    }
                });
            }
        }
    }

    fn publish_followers(&self, followers: &Followers, model: ModelId) {
        for model in followers.get(&model).into_iter().flatten() {
            self.pubsub.publish(Change::any(&self.meta.model(*model).name));
        }
    }

    /// Asks the database about its foreign keys, once.
    pub(crate) async fn followers(&self) -> Option<&Followers> {
        let followers = self.followers.get_or_try_init(|| async {
            let pairs = text_rows::one_for(&mut *self.executor().await?, FOLLOWERS, "").await?;
            let pairs: Vec<(Table, Table)> = serde_json::from_str(&pairs).map_err(|e| Error::new(e.to_string()))?;

            let mut followers = Followers::new();
            for (from, changed) in &pairs {
                for model in from.models(self) {
                    followers.entry(model).or_default().extend(changed.models(self));
                }
            }

            Ok::<_, Error>(followers)
        });

        let failed = "reading the foreign keys failed: rows deleted along are not announced";
        followers.await.inspect_err(|e| tracing::warn!(error = %e, "{failed}")).ok()
    }
}

impl Table {
    fn models(&self, shared: &Shared) -> impl Iterator<Item = ModelId> {
        shared.meta.models().map(|m| m.id).filter(|id| self.is_of(shared, *id))
    }

    /// Whether the rows of `model` are in it.
    pub fn is_of(&self, shared: &Shared, model: ModelId) -> bool {
        let (schema, name) = split_table_name(&shared.db.schema().table_for(model).name);
        unescaped(name) == self.name && schema.map_or(self.visible, |schema| unescaped(schema) == self.schema)
    }
}
