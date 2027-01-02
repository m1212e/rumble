//! Announcing changes made outside the engine, so query subscriptions run
//! again.

use toasty::Db;
#[cfg(feature = "runtime-schema")]
use tokio::sync::mpsc::UnboundedReceiver;

use crate::engine::meta::Meta;
use crate::engine::pubsub::{self, Change, ChangeKind};
use crate::engine::{Builder, Engine, Json, sql_bridge};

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
        self.shared.publish(change_of(self.model_name(table), kind, keys));
    }

    /// Has the other instances look at these tables made at runtime, or at all.
    #[cfg(feature = "runtime-schema")]
    pub(crate) fn runtime_tables_changed(&self, names: Option<Vec<String>>) {
        self.shared.pubsub.tell_others(&Change::runtime_tables(names));
    }

    /// What other instances say of these tables, see `PubSub::runtime_tables`.
    #[cfg(feature = "runtime-schema")]
    pub(crate) fn changes_of_runtime_tables(&self) -> Option<UnboundedReceiver<Change>> {
        self.shared.pubsub.runtime_tables()
    }

    /// The model a database table (or model name) belongs to, so changes
    /// can be announced by either.
    pub(crate) fn model_name(&self, table: &str) -> String {
        model_name(&self.shared.meta, &self.shared.db, table)
    }

    /// Delivers a change another instance announced, as its message (see
    /// [`pubsub`]).
    pub fn notify(&self, message: &str) {
        self.shared.pubsub.receive(&self.shared.instance, message);
    }
}

/// Before the engine is built nobody can have subscribed here, but on other
/// instances they may.
impl Builder {
    /// Like [`Engine::changed`].
    pub fn changed(&mut self, table: &str) {
        self.tell_others(&[Change::any(model_name(&self.meta, &self.db, table))]);
    }

    /// Like [`Engine::changed_rows`].
    pub fn changed_rows<K: Into<Json>>(&mut self, table: &str, kind: ChangeKind, keys: impl IntoIterator<Item = K>) {
        let mut changes = vec![change_of(model_name(&self.meta, &self.db, table), kind, keys)];
        if kind == ChangeKind::Delete {
            // rows of any model may be gone along: the engine asks for the foreign keys
            changes.extend(self.meta.models().map(|m| Change::any(&m.name)));
        }

        self.tell_others(&changes);
    }

    /// Like `Engine::runtime_tables_changed`.
    #[cfg(feature = "runtime-schema")]
    pub(crate) fn runtime_tables_changed(&mut self, names: Option<Vec<String>>) {
        self.tell_others(&[Change::runtime_tables(names)]);
    }

    fn tell_others(&mut self, changes: &[Change]) {
        if let Some(forward) = self.forward() {
            changes.iter().for_each(|change| forward(&change.encode()));
        }
    }
}

fn change_of<K: Into<Json>>(model: String, kind: ChangeKind, keys: impl IntoIterator<Item = K>) -> Change {
    let keys = keys
        .into_iter()
        .map(|k| match k.into() {
            Json::Array(values) => pubsub::key_text(&values),
            single => pubsub::key_text(&[single]),
        })
        .collect();

    Change { model, rows: Some((kind, keys)) }
}

fn model_name(meta: &Meta, db: &Db, table: &str) -> String {
    if meta.by_name(table).is_ok() {
        return table.to_owned();
    }

    let schema = db.schema();
    meta.models()
        .find(|m| sql_bridge::unescaped(sql_bridge::split_table_name(&schema.table_for(m.id).name).1) == table)
        .map_or_else(|| table.to_owned(), |m| m.name.clone())
}
