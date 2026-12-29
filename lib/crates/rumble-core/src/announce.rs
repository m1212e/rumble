//! Announcing changes made outside the engine, so query subscriptions run
//! again.

use crate::pubsub::{self, Change, ChangeKind};
use crate::{Engine, Json, sql_bridge};

impl Engine {
    /// Announces that rows of `table` changed outside the engine, e.g. by raw
    /// SQL, so every query subscription reading it runs again. Forwarded like the
    /// engine's own writes. When you know the rows, [`Engine::changed_rows`]
    /// re-runs only the query subscriptions they concern.
    pub fn changed(&self, table: &str) {
        self.shared.pubsub.publish(Change::any(self.model_name(table)));
    }

    /// Announces a change of these rows of `table`, by primary key; an array of
    /// values for composite keys. Query subscriptions that hold one of them run
    /// again, and those that new or updated rows may enter.
    pub fn changed_rows<K: Into<Json>>(&self, table: &str, kind: ChangeKind, keys: impl IntoIterator<Item = K>) {
        let keys = keys
            .into_iter()
            .map(|k| match k.into() {
                Json::Array(values) => pubsub::key_text(&values),
                single => pubsub::key_text(&[single]),
            })
            .collect();

        self.shared.publish(Change { model: self.model_name(table), rows: Some((kind, keys)) });
    }

    /// The model a database table (or model name) belongs to, so changes
    /// can be announced by either.
    pub(crate) fn model_name(&self, table: &str) -> String {
        if self.shared.meta.by_name(table).is_ok() {
            return table.to_owned();
        }

        let schema = self.shared.db.schema();

        self.shared
            .meta
            .models()
            .find(|m| sql_bridge::unescaped(sql_bridge::split_table_name(&schema.table_for(m.id).name).1) == table)
            .map_or_else(|| table.to_owned(), |m| m.name.clone())
    }

    /// Delivers a change another instance announced, as its message (see
    /// [`pubsub`]).
    pub fn notify(&self, message: &str) {
        self.shared.pubsub.receive(&self.shared.instance, message);
    }
}
