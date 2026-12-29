//! Writing rows through the caller's abilities.

use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{self, Expr, Path, Query, Returning, Statement, Value};

use super::lost_rows::Lost;
use super::{ListArgs, Page, Row, key_chunks, key_filter, key_text};
use crate::Error;
use crate::abilities::Resolved;
use crate::filter;
use crate::meta::ModelMeta;
use crate::plan::{PlanError, Select};
use crate::pubsub::{Change, ChangeKind};
use crate::session::Session;
use crate::sql_bridge::marked;

/// New values by field index.
pub type Assignments = Vec<(usize, Expr)>;

/// How many rows a write may match.
#[derive(Debug, Clone, Copy)]
pub enum Matches {
    Any,

    /// At least one that the caller can read. Otherwise nothing changes and the
    /// write fails.
    Some,

    /// Exactly one, which the caller can read. Otherwise nothing changes and
    /// the write fails.
    One,
}

impl Matches {
    /// Refuses to `action` this many rows of `m`.
    fn check(self, rows: usize, m: &ModelMeta, action: &str) -> Result<(), Error> {
        match (self, rows) {
            (Matches::Any, _) | (Matches::Some, 1..) | (Matches::One, 1) => Ok(()),
            (Matches::Some | Matches::One, 0) => Err(Error::no_row(&m.name, action)),
            (Matches::One, n) => Err(Error::bad_request(format!("{n} `{}` rows match, one was expected.", m.name))),
        }
    }
}

/// Looks at the rows a write is about to answer with. An error takes the write
/// back.
pub type Accept = Arc<dyn Fn(&[Arc<Row>]) -> Result<(), Error> + Send + Sync>;

/// New rows of a model, by field index.
#[derive(Default)]
pub struct Insert {
    pub rows: Vec<Assignments>,

    /// What the host fills in per row. The caller needs no right to set these
    /// columns.
    pub defaults: Vec<Assignments>,

    pub accept: Option<Accept>,
}

/// An update of the rows of a model.
pub struct Update<'a> {
    /// The rows to change: their condition, order and page.
    pub rows: ListArgs,

    /// The new values. Without any, nothing is written.
    pub set: Assignments,

    /// What the host fills in. The caller needs no right to set these columns.
    pub defaults: Assignments,

    /// The action whose ability has to allow the update.
    pub action: &'a str,

    pub matches: Matches,
    pub accept: Option<Accept>,
}

/// A deletion of the rows of a model.
pub struct Delete<'a> {
    /// The rows to delete: their condition, order and page.
    pub rows: ListArgs,

    /// The action whose ability has to allow the deletion.
    pub action: &'a str,

    pub matches: Matches,
    pub accept: Option<Accept>,
}

/// A write of existing rows, checked against the caller's ability.
pub(super) struct Allowed {
    pub model: ModelMeta,
    pub ability: Arc<Resolved>,
    pub action: String,
    matches: Matches,
    accept: Option<Accept>,

    /// Set when the write fails because of a row that left the rules.
    pub lost: Mutex<Option<Lost>>,
}

impl Allowed {
    fn new(model: ModelMeta, ability: Arc<Resolved>, action: &str, matches: Matches, accept: Option<Accept>) -> Self {
        Self { model, ability, action: action.into(), matches, accept, lost: Mutex::default() }
    }

    fn accept(&self, rows: &[Arc<Row>]) -> Result<(), Error> {
        self.matches.check(rows.len(), &self.model, &self.action)?;
        self.accept.as_ref().map_or(Ok(()), |accept| accept(rows))
    }
}

/// The new values of an update.
pub(super) struct NewValues {
    /// The columns the caller may set on some rows only, with a filter for
    /// these rows.
    pub partly_granted: Vec<(String, Expr)>,

    pub assignments: Assignments,
}

impl Session {
    /// Inserts rows the caller may `action` (usually `create`), returning
    /// them as the caller may read them, in the order they came in. Each row
    /// must match the action's filter and only set columns the action grants on
    /// every row; when a row does not, nothing is inserted and the call fails.
    pub async fn insert_rows(&self, model: ModelId, insert: Insert, action: &str) -> Result<Vec<Arc<Row>>, Error> {
        let Insert { rows, defaults, accept } = insert;
        let ability = self.write_ability(model, action).await?;
        let m = self.meta().model(model).clone();
        if ability.blocked {
            return Err(Error::forbidden(format!("Not allowed to {action} `{}`", m.name)));
        }

        let mut defaults = defaults.into_iter();
        let records = rows
            .into_iter()
            .map(|row| new_record(&m, &ability, defaults.next().unwrap_or_default(), row))
            .collect::<Result<Vec<_>, _>>()?;

        if records.is_empty() {
            return Ok(vec![]);
        }

        let write = Arc::new(Allowed::new(m, ability, action, Matches::Any, accept));
        let running = write.clone();
        let inserted = self.atomically(move |s| Box::pin(async move { s.run_insert(records, &running).await })).await;
        self.explained(inserted, &write, ChangeKind::Insert).await
    }

    async fn run_insert(&self, records: Vec<Expr>, write: &Allowed) -> Result<Vec<Arc<Row>>, Error> {
        let m = &write.model;
        let mut keys = Vec::new();
        for records in records.chunks(records_at_once(m)) {
            keys.extend(self.insert_unchecked(m, records.to_vec()).await?);
        }

        // the rows as inserted must be rows the caller may create
        if !self.still_allowed(write, &keys).await? {
            return Err(Error::forbidden(format!("Not allowed to {} this `{}`", write.action, m.name)));
        }

        self.finish_write(write, ChangeKind::Insert, keys).await
    }

    /// Reads written rows for the caller and announces them.
    async fn finish_write(
        &self,
        write: &Allowed,
        kind: ChangeKind,
        keys: Vec<Vec<Value>>,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let model = write.model.id;
        let rows = self.read_by_keys(model, keys.clone(), None).await;
        if let Ok(rows) = &rows {
            write.accept(rows)?;
        }

        // the rows did change, even when reading them again failed
        self.changed(model, kind, &keys);
        rows
    }

    /// The caller's ability to write rows of `model`, and in passing the one to
    /// read what was written: rules may ask the database, and must not wait for
    /// a connection while the write's transaction holds one.
    async fn write_ability(&self, model: ModelId, action: &str) -> Result<Arc<Resolved>, Error> {
        self.ability(model, &self.shared.read_action).await?;
        self.ability(model, action).await
    }

    /// Inserts records of `m`; their primary keys.
    async fn insert_unchecked(&self, m: &ModelMeta, mut records: Vec<Expr>) -> Result<Vec<Vec<Value>>, Error> {
        for record in &mut records {
            if let Expr::Record(record) = record {
                record.fields.iter_mut().for_each(mark_nulls);
            }
        }

        let insert = stmt::Insert {
            target: stmt::InsertTarget::Model(m.id),
            source: Query::values(stmt::Values::new(records)),
            upsert: None,
            returning: Some(Returning::Model { include: vec![] }),
        };

        let inserted = self.exec(Statement::Insert(insert)).await?;
        inserted.into_iter().map(|record| Ok(Row::from_record(m, record)?.key(&m.primary_key))).collect()
    }

    /// Deletes rows the caller may `action` (usually `delete`), returning them
    /// as the caller could read them before.
    pub async fn delete_rows(&self, model: ModelId, delete: Delete<'_>) -> Result<Vec<Arc<Row>>, Error> {
        let deleted = self.deleting(model, delete, |s, rows, write| Box::pin(s.run_delete(rows, write))).await?;
        self.remember_deleted(&deleted);
        Ok(deleted)
    }

    /// Runs a deletion, entirely or not at all.
    pub(super) async fn deleting<T>(
        &self,
        model: ModelId,
        delete: Delete<'_>,
        run: impl for<'a> FnOnce(&'a Session, ListArgs, &'a Allowed) -> BoxFuture<'a, Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        let Delete { rows, action, matches, accept } = delete;
        let ability = self.write_ability(model, action).await?;
        let write = Arc::new(Allowed::new(self.meta().model(model).clone(), ability, action, matches, accept));
        // known when the delete is announced
        if self.shared.pubsub.has_listeners() {
            self.shared.followers().await;
        }

        let running = write.clone();
        let deleted = self.atomically(move |s| Box::pin(async move { run(s, rows, &running).await })).await;
        self.explained(deleted, &write, ChangeKind::Delete).await
    }

    async fn run_delete(&self, rows: ListArgs, write: &Allowed) -> Result<Vec<Arc<Row>>, Error> {
        let m = &write.model;
        let targets = self.targets(rows, write).await?;
        self.note_loaded(targets.len(), write);
        if targets.is_empty() {
            return Ok(vec![]);
        }

        let keys = keys_of(&targets, &m.primary_key);
        let before = self.read_by_keys(m.id, keys.clone(), None).await?;
        write.accept(&before)?;

        self.delete_keys(write, &keys).await?;
        Ok(before)
    }

    /// Deletes the rows with these keys and announces it.
    pub(super) async fn delete_keys(&self, write: &Allowed, keys: &[Vec<Value>]) -> Result<(), Error> {
        let m = &write.model;
        self.delete_matching(m.id, key_filter(m.id, &m.primary_key, keys.to_vec())).await?;
        self.changed(m.id, ChangeKind::Delete, keys);
        Ok(())
    }

    /// Deletes the rows matching `filter`, without any checks; how many there
    /// were. Toasty's own
    /// delete changes related rows too, whatever the foreign keys say, and
    /// never ends for a table with a relation to itself.
    pub(super) async fn delete_matching(&self, model: ModelId, filter: Expr) -> Result<u64, Error> {
        let failed = |e| match e {
            PlanError::Failed(e) => e,
            PlanError::Unsupported(why) => Error::new(format!("the rows to delete can't be written as SQL: {why}")),
        };

        let statement = match self.delete_statement(model, &filter) {
            Ok(statement) => statement,
            Err(PlanError::Failed(e)) => return Err(e),
            // a condition SQL can't express: by key
            Err(PlanError::Unsupported(_)) => {
                let pk = &self.meta().model(model).primary_key;
                let rows = self.select_all(model, filter).await?;
                if rows.is_empty() {
                    return Ok(0);
                }

                self.delete_statement(model, &key_filter(model, pk, keys_of(&rows, pk))).map_err(failed)?
            }
        };

        Ok(statement.exec(&mut *self.db().await?).await?)
    }

    /// Updates rows the caller may `action`, returning them as the caller may
    /// read them. Like inserts, it may only set columns the action grants on the
    /// rows it changes, and the rows must still be rows the caller may `action`
    /// afterwards; otherwise nothing changes and the call fails.
    pub async fn update_rows(&self, model: ModelId, update: Update<'_>) -> Result<Vec<Arc<Row>>, Error> {
        self.updating(model, update, |s, rows, write, values| Box::pin(s.run_update(rows, write, values))).await
    }

    /// Runs an update, entirely or not at all.
    pub(super) async fn updating<T>(
        &self,
        model: ModelId,
        update: Update<'_>,
        run: impl for<'a> FnOnce(&'a Session, ListArgs, &'a Allowed, &'a NewValues) -> BoxFuture<'a, Result<T, Error>>
        + Send
        + 'static,
    ) -> Result<T, Error> {
        let Update { rows, set, defaults, action, matches, accept } = update;
        let ability = self.write_ability(model, action).await?;
        let m = self.meta().model(model).clone();
        let partly_granted = grants_to_set(&m, &ability, &set)?;
        let assignments = if set.is_empty() { set } else { [defaults, set].concat() };
        let values = NewValues { partly_granted, assignments };
        let write = Arc::new(Allowed::new(m, ability, action, matches, accept));

        let running = write.clone();
        let updated = self.atomically(move |s| Box::pin(async move { run(s, rows, &running, &values).await })).await;

        self.tell_lost(&write).await;
        self.explained(updated, &write, ChangeKind::Update).await
    }

    async fn run_update(&self, rows: ListArgs, write: &Allowed, values: &NewValues) -> Result<Vec<Arc<Row>>, Error> {
        let m = &write.model;
        let before = self.targets(rows, write).await?;
        self.note_loaded(before.len(), write);
        let keys = keys_of(&before, &m.primary_key);
        if keys.is_empty() || values.assignments.is_empty() {
            let rows = self.read_by_keys(m.id, keys, None).await?;
            write.accept(&rows)?;
            return Ok(rows);
        }

        self.update_keys(write, values, &keys).await?;
        self.finish_write(write, ChangeKind::Update, keys).await
    }

    /// Updates the rows with these keys, which the caller may change before and
    /// after.
    pub(super) async fn update_keys(
        &self,
        write: &Allowed,
        values: &NewValues,
        keys: &[Vec<Value>],
    ) -> Result<(), Error> {
        let m = &write.model;
        self.check_partly_granted(write, values, keys).await?;

        let mut updated = 0;
        for keys in key_chunks(keys.to_vec()) {
            let rows = key_filter(m.id, &m.primary_key, keys);
            updated += self.update_unchecked(m, rows, &values.assignments).await?;
        }

        if updated != keys.len() {
            return Err(Error::forbidden(format!("Not allowed to {} this `{}` like that", write.action, m.name)));
        }

        if !self.still_allowed(write, keys).await? {
            return Err(self.refuse_lost(write, values, keys).await);
        }

        Ok(())
    }

    /// The rows a write goes to, as many as it may match. They stay as they
    /// are until the transaction ends: of two callers who want the same row, the
    /// second one waits and then finds it as the first one left it.
    pub(super) async fn targets(&self, rows: ListArgs, write: &Allowed) -> Result<Vec<Row>, Error> {
        let Allowed { model: m, ability, action, .. } = write;
        let mut args = ListArgs { filter: Some(ability.narrow(rows.filter.clone())), ..rows };

        // two writes that lock the same rows do so in the same order
        args.order.extend(self.key_order(m.id));

        let select = |args| Select { args, lock: true, ..Default::default() };
        let targets = if self.shared.abilities.has_app_filter(m.id, action) {
            // the page counts the rows the filters keep
            let page = Page::new(args.limit.take(), args.offset.take());
            let rows = self.select(m.id, select(args)).await?;
            page.of(self.app_filter_unmasked(m.id, action, rows).await?).collect()
        } else {
            self.select(m.id, select(args)).await?
        };

        write.matches.check(targets.len(), m, action)?;
        Ok(targets)
    }

    /// Whether the caller may (still) write all rows with these keys, as they
    /// are now.
    async fn still_allowed(&self, write: &Allowed, keys: &[Vec<Value>]) -> Result<bool, Error> {
        let Allowed { model: m, ability, action, .. } = write;
        let filtered = self.shared.abilities.has_app_filter(m.id, action);
        if !filtered && filter::is_always(&ability.filter) {
            return Ok(true);
        }

        let rows = ability.narrow(Some(key_filter(m.id, &m.primary_key, keys.to_vec())));
        if !filtered {
            return Ok(self.count_matching(m.id, rows).await? as usize == keys.len());
        }

        let rows = self.select_all(m.id, rows).await?;
        Ok(self.app_filter_unmasked(m.id, action, rows).await?.len() == keys.len())
    }

    /// Refuses to set a column that is not granted on all rows with these keys.
    async fn check_partly_granted(
        &self,
        write: &Allowed,
        values: &NewValues,
        keys: &[Vec<Value>],
    ) -> Result<(), Error> {
        let m = &write.model;
        for (column, granted) in &values.partly_granted {
            let rows = key_filter(m.id, &m.primary_key, keys.to_vec());
            let granted = filter::and(vec![rows, granted.clone()]);
            if self.count_matching(m.id, granted).await? as usize != keys.len() {
                return Err(not_allowed_to_set(column, m));
            }
        }

        Ok(())
    }

    /// Updates the rows matching `filter`; how many there were.
    async fn update_unchecked(&self, m: &ModelMeta, filter: Expr, set: &[(usize, Expr)]) -> Result<usize, Error> {
        let key = m.primary_key.iter().map(|f| Path::field(m.id, *f).into_stmt()).collect();
        let mut update = Query::new_select(m.id, filter).update();
        update.returning = Some(Returning::Project(Expr::record_from_vec(key)));
        for (index, value) in set {
            let mut value = value.clone();
            mark_nulls(&mut value);
            update.assignments.set(stmt::Projection::single(*index), value);
        }

        Ok(self.exec(Statement::Update(update)).await?.len())
    }

    /// Announces a write of these rows of `model` to query subscriptions.
    pub(super) fn changed(&self, model: ModelId, kind: ChangeKind, keys: &[Vec<Value>]) {
        let keys = keys.iter().map(|k| key_text(k)).collect();
        self.announce(Change { model: self.shared.meta.model(model).name.clone(), rows: Some((kind, keys)) });
    }
}

/// How many new rows of `m` go into one statement, which has at most 65,535
/// parameters.
fn records_at_once(m: &ModelMeta) -> usize {
    (60_000 / m.field_count.max(1)).max(1)
}

/// See [`marked`].
fn mark_nulls(value: &mut Expr) {
    if let Expr::Value(list @ Value::List(_)) = value {
        *list = marked(std::mem::replace(list, Value::Null));
    }
}

pub(super) fn keys_of(rows: &[Row], pk: &[usize]) -> Vec<Vec<Value>> {
    rows.iter().map(|r| r.key(pk)).collect()
}

fn not_allowed_to_set(column: &str, m: &ModelMeta) -> Error {
    Error::forbidden(format!("Not allowed to set `{column}` of `{}`", m.name))
}

/// A new row of `m`: what the host fills in, then what the caller sets.
fn new_record(m: &ModelMeta, ability: &Resolved, defaults: Assignments, row: Assignments) -> Result<Expr, Error> {
    let mut fields = vec![Expr::Default; m.field_count];
    // Toasty has no default for these
    for c in m.columns.iter().filter(|c| c.nullable && c.is_embedded()) {
        fields[c.index] = Expr::Value(Value::Null);
    }

    for (index, value) in defaults {
        fields[index] = value;
    }

    for (index, value) in row {
        let c = m.column_at(index)?;
        if !filter::is_always(&ability.exposing(index)) {
            return Err(not_allowed_to_set(&c.name, m));
        }

        fields[index] = value;
    }

    if let Some(c) = m.columns.iter().find(|c| c.is_embedded() && matches!(fields[c.index], Expr::Default)) {
        return Err(Error::bad_request(format!("`{}` of a new `{}` is missing", c.name, m.name)));
    }

    Ok(Expr::record_from_vec(fields))
}

/// The columns of `set` the caller may set on some rows only, each with a
/// filter for these rows. An error for one it may never set.
fn grants_to_set(m: &ModelMeta, ability: &Resolved, set: &Assignments) -> Result<Vec<(String, Expr)>, Error> {
    let mut partly = Vec::new();
    for (index, _) in set {
        let name = &m.column_at(*index)?.name;
        if m.primary_key.contains(index) {
            // the rows are found again by their keys afterwards
            return Err(Error::bad_request(format!(
                "`{name}` is the primary key of `{}`: update can't change it",
                m.name
            )));
        }

        let granted = ability.exposing(*index);
        if filter::is_never(&granted) {
            return Err(not_allowed_to_set(name, m));
        }

        if !filter::is_always(&granted) {
            partly.push((name.clone(), granted));
        }
    }

    Ok(partly)
}
