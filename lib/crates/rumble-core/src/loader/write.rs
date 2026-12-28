//! Writing rows through the caller's abilities.

use std::collections::HashSet;
use std::sync::Arc;

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{self, Expr, Path, Query, Returning, Statement, Value};

use super::{ListArgs, Row, key_chunks, key_filter, key_text, resolve_limit};
use crate::Error;
use crate::abilities::Resolved;
use crate::filter;
use crate::meta::ModelMeta;
use crate::plan::{PlanError, Select};
use crate::pubsub::{Change, ChangeKind};
use crate::session::Session;
use crate::sql_bridge::marked;
use crate::where_input;

/// A row or its changes, from the host.
type JsonRow = serde_json::Map<String, serde_json::Value>;

/// New values by field index.
pub type Assignments = Vec<(usize, Expr)>;

/// How many rows a write may match.
#[derive(Debug, Clone, Copy)]
pub enum Matches {
    Any,

    /// Exactly one, which the caller can read. Otherwise nothing changes and
    /// the write fails.
    One,
}

impl Matches {
    /// Refuses to `action` this many rows of `m`.
    fn check(self, rows: usize, m: &ModelMeta, action: &str) -> Result<(), Error> {
        match (self, rows) {
            (Matches::Any, _) | (Matches::One, 1) => Ok(()),
            (Matches::One, 0) => Err(Error::not_found(format!("No matching `{}` row to {action}.", m.name))),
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
struct Allowed {
    model: ModelMeta,
    ability: Arc<Resolved>,
    action: String,
    matches: Matches,
    accept: Option<Accept>,

    /// Runs in a transaction: its rows are locked, and it is taken back as a
    /// whole when it fails.
    atomic: bool,
}

impl Allowed {
    /// The rows with these keys, for a statement that changes them. Without a
    /// lock they may have changed since, so what allows the write counts again.
    fn by_key(&self, keys: Vec<Vec<Value>>, granted: &[(String, Expr)]) -> Expr {
        let by_key = key_filter(self.model.id, &self.model.primary_key, keys);
        if self.atomic {
            return by_key;
        }

        let granted = granted.iter().map(|(_, granted)| granted.clone());
        self.ability.narrow(Some(filter::and(granted.chain([by_key]).collect())))
    }

    fn accept(&self, rows: &[Arc<Row>]) -> Result<(), Error> {
        self.matches.check(rows.len(), &self.model, &self.action)?;
        self.accept.as_ref().map_or(Ok(()), |accept| accept(rows))
    }
}

/// The new values of an update.
struct NewValues {
    /// The columns the caller may set on some rows only, with a filter for
    /// these rows.
    partly_granted: Vec<(String, Expr)>,

    assignments: Assignments,
}

impl Session {
    /// Inserts rows the caller may `action` (usually `create`), returning
    /// them as the caller may read them. Each row must match the action's
    /// filter and only set columns the action grants on every row; when a
    /// row does not, nothing is inserted and the call fails.
    pub async fn insert(
        &self,
        model: ModelId,
        rows: &[JsonRow],
        action: &str,
    ) -> Result<Vec<serde_json::Value>, Error> {
        let rows = rows.iter().map(|r| self.assignments(model, r)).collect::<Result<_, _>>()?;
        let rows = self.insert_rows(model, Insert { rows, ..Default::default() }, action).await?;
        rows.iter().map(|r| r.to_json(self.meta())).collect()
    }

    /// [`insert`](Self::insert) of rows given as the fields they set, returning
    /// the rows as the caller may read them, in the order they came in.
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

        let action = action.to_string();
        self.atomically(move |s, atomic| {
            let write = Allowed { model: m, ability, action, matches: Matches::Any, accept, atomic };
            Box::pin(async move { s.run_insert(records, &write).await })
        })
        .await
    }

    async fn run_insert(&self, records: Vec<Expr>, write: &Allowed) -> Result<Vec<Arc<Row>>, Error> {
        let m = &write.model;
        let mut keys = Vec::new();
        for records in records.chunks(records_at_once(m)) {
            match self.insert_unchecked(m, records.to_vec()).await {
                Ok(inserted) => keys.extend(inserted),
                Err(e) => {
                    self.undo_insert(write, keys).await?;
                    return Err(e);
                }
            }
        }

        // the rows as inserted must be rows the caller may create
        if !self.still_allowed(write, &keys).await? {
            self.undo_insert(write, keys).await?;
            return Err(Error::forbidden(format!("Not allowed to {} this `{}`", write.action, m.name)));
        }

        let rows = self.read_by_keys(m.id, keys.clone(), None).await;
        if let Ok(rows) = &rows
            && let Err(refused) = write.accept(rows)
        {
            self.undo_insert(write, keys).await?;
            return Err(refused);
        }

        self.changed(m.id, ChangeKind::Insert, &keys);
        rows
    }

    /// Takes back what an insert added, where no transaction does.
    async fn undo_insert(&self, write: &Allowed, keys: Vec<Vec<Value>>) -> Result<(), Error> {
        if write.atomic || keys.is_empty() {
            return Ok(());
        }

        let m = &write.model;
        self.delete_matching(m.id, key_filter(m.id, &m.primary_key, keys)).await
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

    /// Deletes the rows matching `filter` the caller may `action` (usually
    /// `delete`), returning them as they were.
    pub async fn delete(&self, model: ModelId, filter: Expr, action: &str) -> Result<Vec<serde_json::Value>, Error> {
        let rows = ListArgs { filter: Some(filter), ..Default::default() };
        let rows = self.delete_rows(model, Delete { rows, action, matches: Matches::Any, accept: None }).await?;
        rows.iter().map(|r| r.to_json(self.meta())).collect()
    }

    /// [`delete`](Self::delete) of as many rows as `matches` says, returning
    /// them as the caller could read them before.
    pub async fn delete_rows(&self, model: ModelId, delete: Delete<'_>) -> Result<Vec<Arc<Row>>, Error> {
        let Delete { rows, action, matches, accept } = delete;
        let ability = self.write_ability(model, action).await?;
        let m = self.meta().model(model).clone();
        let action = action.to_string();
        let along = self.changes_after_delete(model).await;

        let deleted = self
            .atomically(move |s, atomic| {
                let write = Allowed { model: m, ability, action, matches, accept, atomic };
                Box::pin(async move { s.run_delete(rows, &write, along).await })
            })
            .await?;

        self.remember_deleted(&deleted);
        Ok(deleted)
    }

    async fn run_delete(&self, rows: ListArgs, write: &Allowed, along: Vec<Change>) -> Result<Vec<Arc<Row>>, Error> {
        let m = &write.model;
        let targets = self.targets(rows, write).await?;
        if targets.is_empty() {
            return Ok(vec![]);
        }

        let keys = keys_of(&targets, &m.primary_key);
        let before = self.read_by_keys(m.id, keys.clone(), None).await?;
        write.accept(&before)?;

        self.delete_matching(m.id, write.by_key(keys.clone(), &[])).await?;
        self.changed(m.id, ChangeKind::Delete, &keys);
        along.into_iter().for_each(|change| self.announce(change));
        Ok(before)
    }

    /// Deletes the rows matching `filter`, without any checks. Toasty's own
    /// delete changes related rows too, whatever the foreign keys say, and
    /// never ends for a table with a relation to itself.
    async fn delete_matching(&self, model: ModelId, filter: Expr) -> Result<(), Error> {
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
                    return Ok(());
                }

                self.delete_statement(model, &key_filter(model, pk, keys_of(&rows, pk))).map_err(failed)?
            }
        };

        statement.exec(&mut self.db()).await?;
        Ok(())
    }

    /// Updates the rows matching `filter` the caller may `action`, returning
    /// them as the caller may read them. Like inserts, it may only set
    /// columns the action grants on the rows it changes, and the rows must
    /// still be rows the caller may `action` afterwards; otherwise nothing
    /// changes and the call fails.
    pub async fn update(
        &self,
        model: ModelId,
        filter: Expr,
        set: &JsonRow,
        action: &str,
    ) -> Result<Vec<serde_json::Value>, Error> {
        let rows = ListArgs { filter: Some(filter), ..Default::default() };
        let set = self.assignments(model, set)?;
        let update = Update { rows, set, defaults: vec![], action, matches: Matches::Any, accept: None };
        let rows = self.update_rows(model, update).await?;
        rows.iter().map(|r| r.to_json(self.meta())).collect()
    }

    /// [`update`](Self::update) of as many rows as `matches` says, with the
    /// new values by field index. Returns the rows as the caller may read them.
    pub async fn update_rows(&self, model: ModelId, update: Update<'_>) -> Result<Vec<Arc<Row>>, Error> {
        let Update { rows, set, defaults, action, matches, accept } = update;
        let ability = self.write_ability(model, action).await?;
        let m = self.meta().model(model).clone();
        let partly_granted = grants_to_set(&m, &ability, &set)?;
        let assignments = if set.is_empty() { set } else { [defaults, set].concat() };
        let action = action.to_string();

        self.atomically(move |s, atomic| {
            let write = Allowed { model: m, ability, action, matches, accept, atomic };
            let values = NewValues { partly_granted, assignments };
            Box::pin(async move { s.run_update(rows, &write, &values).await })
        })
        .await
    }

    async fn run_update(&self, rows: ListArgs, write: &Allowed, values: &NewValues) -> Result<Vec<Arc<Row>>, Error> {
        let m = &write.model;
        let before = self.targets(rows, write).await?;
        let keys = keys_of(&before, &m.primary_key);
        if keys.is_empty() || values.assignments.is_empty() {
            let rows = self.read_by_keys(m.id, keys, None).await?;
            write.accept(&rows)?;
            return Ok(rows);
        }

        self.check_partly_granted(write, values, &keys).await?;

        let mut updated = Vec::new();
        for keys in key_chunks(keys.clone()) {
            let rows = write.by_key(keys, &values.partly_granted);
            updated.extend(self.update_unchecked(m, rows, &values.assignments).await?);
        }

        // every row, and as updated they must still be rows the caller may change
        if updated.len() != keys.len() || !self.still_allowed(write, &keys).await? {
            self.undo_update(write, values, &before, &updated).await?;
            return Err(Error::forbidden(format!("Not allowed to {} this `{}` like that", write.action, m.name)));
        }

        let rows = self.read_by_keys(m.id, keys.clone(), None).await;
        if let Ok(rows) = &rows
            && let Err(refused) = write.accept(rows)
        {
            self.undo_update(write, values, &before, &updated).await?;
            return Err(refused);
        }

        // the rows did change, even when reading them again failed
        self.changed(m.id, ChangeKind::Update, &keys);
        rows
    }

    /// The rows a write goes to, as many as it may match. In a transaction they
    /// stay as they are until it ends: of two callers who want the same row, the
    /// second one waits and then finds it as the first one left it.
    async fn targets(&self, rows: ListArgs, write: &Allowed) -> Result<Vec<Row>, Error> {
        let Allowed { model: m, ability, action, .. } = write;
        let limit = resolve_limit(ability.limit, rows.limit, None);
        let mut args = ListArgs { filter: Some(ability.narrow(rows.filter.clone())), limit, ..rows };

        // two writes that lock the same rows do so in the same order
        args.order.extend(self.key_order(m.id));

        let select = |args| Select { args, mask: None, lock: write.atomic };
        let targets = if self.shared.abilities.has_app_filter(m.id, action) {
            // the page counts the rows the filters keep
            let (limit, offset) = (args.limit.take(), args.offset.take());
            let size = |n: i64| usize::try_from(n.max(0)).unwrap_or(usize::MAX);
            let rows = self.select(m.id, select(args)).await?;
            let kept = self.app_filter_unmasked(m.id, action, rows).await?.into_iter();
            kept.skip(offset.map_or(0, size)).take(limit.map_or(usize::MAX, size)).collect()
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

    /// Updates the rows matching `filter`; their primary keys.
    async fn update_unchecked(
        &self,
        m: &ModelMeta,
        filter: Expr,
        set: &[(usize, Expr)],
    ) -> Result<Vec<Vec<Value>>, Error> {
        let key = m.primary_key.iter().map(|f| Path::field(m.id, *f).into_stmt()).collect();
        let mut update = Query::new_select(m.id, filter).update();
        update.returning = Some(Returning::Project(Expr::record_from_vec(key)));
        for (index, value) in set {
            let mut value = value.clone();
            mark_nulls(&mut value);
            update.assignments.set(stmt::Projection::single(*index), value);
        }

        let updated = self.exec(Statement::Update(update)).await?;

        updated
            .into_iter()
            .map(|key| match key {
                Value::Record(key) => Ok(key.fields.into_iter().collect()),
                other => Err(Error::new(format!("expected a key, got {other:?}"))),
            })
            .collect()
    }

    /// Puts back what an update changed, where no transaction does. `before`
    /// holds the rows as they were.
    async fn undo_update(
        &self,
        write: &Allowed,
        values: &NewValues,
        before: &[Row],
        updated: &[Vec<Value>],
    ) -> Result<(), Error> {
        if write.atomic {
            return Ok(());
        }

        let m = &write.model;
        let updated: HashSet<String> = updated.iter().map(|key| super::hkey(key)).collect();
        for row in before.iter().filter(|r| updated.contains(&r.hkey(&m.primary_key))) {
            let this = key_filter(m.id, &m.primary_key, vec![row.key(&m.primary_key)]);
            let old = |(index, _): &(usize, Expr)| (*index, Expr::Value(row.values[*index].clone()));
            let old: Assignments = values.assignments.iter().map(old).collect();
            self.update_unchecked(m, this, &old).await?;
        }

        Ok(())
    }

    /// A JSON row as the fields it sets, by field index.
    fn assignments(&self, model: ModelId, row: &JsonRow) -> Result<Assignments, Error> {
        let m = self.meta().model(model);

        row.iter()
            .map(|(name, value)| {
                let c = m.column(name).ok_or_else(|| Error::new(format!("unknown column `{name}` on `{}`", m.name)))?;
                Ok((c.index, Expr::Value(c.from_json(self.meta(), value)?)))
            })
            .collect()
    }

    /// Announces a write of these rows of `model` to query subscriptions.
    fn changed(&self, model: ModelId, kind: ChangeKind, keys: &[Vec<Value>]) {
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

fn keys_of(rows: &[Row], pk: &[usize]) -> Vec<Vec<Value>> {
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
        if !filter::is_always(&where_input::visible(ability, index)) {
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

        let granted = where_input::visible(ability, *index);
        if filter::is_never(&granted) {
            return Err(not_allowed_to_set(name, m));
        }

        if !filter::is_always(&granted) {
            partly.push((name.clone(), granted));
        }
    }

    Ok(partly)
}
