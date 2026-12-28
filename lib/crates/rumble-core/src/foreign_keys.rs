//! Rows that Postgres changes when rows they point at are deleted
//! (`ON DELETE CASCADE`, `SET NULL`, `SET DEFAULT`): subscriptions have to hear
//! of them, too.

use std::collections::{HashMap, HashSet};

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

/// A foreign key that changes the rows it is on.
#[derive(Deserialize)]
struct ForeignKey {
    on: Table,
    references: Table,

    /// `ON DELETE CASCADE`, so rows pointing at the deleted ones change, too.
    cascades: bool,
}

const FOREIGN_KEYS: &str = "
    select coalesce(jsonb_agg(jsonb_build_object(
        'on', jsonb_build_object('schema', f.schema, 'name', f.name, 'visible', f.visible),
        'references', jsonb_build_object('schema', t.schema, 'name', t.name, 'visible', t.visible),
        'cascades', k.confdeltype = 'c') order by k.oid), '[]')::text
    from pg_constraint k,
        lateral (select nspname as schema, relname as name, pg_table_is_visible(c.oid) as visible
            from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.oid = k.conrelid) f,
        lateral (select nspname as schema, relname as name, pg_table_is_visible(c.oid) as visible
            from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.oid = k.confrelid) t
    where k.contype = 'f' and k.confdeltype in ('c', 'n', 'd') and $1::text is not null";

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
            let mut db = self.db();
            let keys = sql_bridge::text(&mut db, FOREIGN_KEYS, "").await?;
            let keys: Vec<ForeignKey> = serde_json::from_str(&keys).map_err(|e| Error::new(e.to_string()))?;
            Ok::<_, Error>(followers(&self.shared, &keys))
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
    fn id(&self) -> (&str, &str) {
        (&self.schema, &self.name)
    }

    fn models(&self, shared: &Shared) -> impl Iterator<Item = ModelId> {
        shared.meta.models().map(|m| m.id).filter(|id| {
            let (schema, name) = split_table_name(&shared.db.schema().table_for(*id).name);
            name == self.name && schema.map_or(self.visible, |schema| schema == self.schema)
        })
    }
}

fn followers(shared: &Shared, keys: &[ForeignKey]) -> Followers {
    let mut followers = Followers::new();
    for ForeignKey { references: from, .. } in keys {
        for model in from.models(shared) {
            let models = || changed_with(from, keys).flat_map(|t| t.models(shared));
            followers.entry(model).or_insert_with(|| {
                let mut seen = HashSet::new();
                models().filter(|m| seen.insert(*m)).collect()
            });
        }
    }

    followers
}

/// The tables whose rows change when rows of `from` are deleted, directly or
/// because rows between them are deleted along.
fn changed_with<'a>(from: &'a Table, keys: &'a [ForeignKey]) -> impl Iterator<Item = &'a Table> {
    let mut changed = Vec::new();
    let mut deleted = vec![from];
    let mut done = 0;
    while let Some(table) = deleted.get(done).copied() {
        done += 1;

        for key in keys.iter().filter(|key| key.references.id() == table.id()) {
            changed.push(&key.on);
            if key.cascades && deleted.iter().all(|t| t.id() != key.on.id()) {
                deleted.push(&key.on);
            }
        }
    }

    changed.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str) -> Table {
        Table { schema: "public".into(), name: name.into(), visible: true }
    }

    fn key(on: &str, references: &str, cascades: bool) -> ForeignKey {
        ForeignKey { on: table(on), references: table(references), cascades }
    }

    #[test]
    fn follows_cascades_only() {
        let keys = [
            key("posts", "users", true),
            key("comments", "posts", true),
            key("badges", "users", false),
            // rows whose `badge` becomes null stay, and so do those that point at them
            key("frames", "badges", true),
            // a tree of comments, and a cycle
            key("comments", "comments", true),
            key("users", "comments", true),
        ];

        let changed = |from| changed_with(&table(from), &keys).map(|t| t.name.clone()).collect::<HashSet<_>>();
        assert_eq!(changed("users"), ["posts", "comments", "badges", "users"].map(String::from).into());
        assert_eq!(changed("badges"), ["frames"].map(String::from).into());
        assert_eq!(changed("frames"), HashSet::new());
    }
}
