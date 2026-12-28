//! Rows that Postgres changes when rows they point at are deleted
//! (`ON DELETE CASCADE`, `SET NULL`, `SET DEFAULT`): subscriptions have to hear
//! of them, too.

use std::collections::HashMap;

use serde::Deserialize;
use toasty_core::schema::app::ModelId;

use crate::Error;
use crate::pubsub::Change;
use crate::session::Session;
use crate::shared::Shared;
use crate::sql_bridge::{self, split_table_name};

/// A table as the connection sees it.
#[derive(Deserialize)]
struct Table {
    schema: String,
    name: String,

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

impl Session {
    /// The changes that follow a delete of rows of `model`. Asks the database
    /// about its foreign keys once, unless nobody would hear of it.
    pub(crate) async fn changes_after_delete(&self, model: ModelId) -> Vec<Change> {
        if !self.shared.pubsub.has_listeners() {
            return vec![];
        }

        let followers = self.shared.followers.get_or_try_init(|| async {
            let mut db = self.db().await?;
            let pairs = sql_bridge::text(&mut *db, FOLLOWERS, "").await?;
            let pairs: Vec<(Table, Table)> = serde_json::from_str(&pairs).map_err(|e| Error::new(e.to_string()))?;

            let mut followers = Followers::new();
            for (from, changed) in &pairs {
                for model in from.models(&self.shared) {
                    followers.entry(model).or_default().extend(changed.models(&self.shared));
                }
            }

            Ok::<_, Error>(followers)
        });

        match followers.await {
            Ok(followers) => {
                let changed = followers.get(&model).into_iter().flatten();
                changed.map(|m| Change::any(&self.meta().model(*m).name)).collect()
            }
            Err(e) => {
                tracing::warn!(error = %e, "reading the foreign keys failed: rows deleted along are not announced");
                vec![]
            }
        }
    }
}

impl Table {
    fn models(&self, shared: &Shared) -> impl Iterator<Item = ModelId> {
        shared.meta.models().map(|m| m.id).filter(|id| {
            let (schema, name) = split_table_name(&shared.db.schema().table_for(*id).name);
            name == self.name && schema.map_or(self.visible, |schema| schema == self.schema)
        })
    }
}
