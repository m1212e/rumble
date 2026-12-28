//! Writing rows through the caller's abilities.

use std::collections::HashSet;
use std::sync::Arc;

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{self, Expr, Path, Query, Returning, Statement, Value};

use super::{Row, key_filter, key_text};
use crate::Error;
use crate::abilities::Resolved;
use crate::filter;
use crate::meta::ModelMeta;
use crate::plan::PlanError;
use crate::pubsub::ChangeKind;
use crate::session::Session;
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

/// An update of the rows of a model.
pub struct Update<'a> {
    pub filter: Expr,

    /// The new values.
    pub set: Assignments,

    /// What the host fills in. The caller needs no right to set these columns.
    pub defaults: Assignments,

    /// The action whose ability has to allow the update.
    pub action: &'a str,

    pub matches: Matches,
}

/// An update checked against the caller's ability, ready to run.
struct AllowedUpdate {
    model: ModelMeta,
    ability: Arc<Resolved>,

    /// The columns the caller may set on some rows only, with a filter for
    /// these rows.
    partly_granted: Vec<(String, Expr)>,

    assignments: Assignments,
    action: String,
    matches: Matches,

    /// Runs in a transaction, which takes the changes back when it fails.
    atomic: bool,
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
        let rows = self.insert_records(model, rows, vec![], action).await?;
        rows.iter().map(|r| r.to_json(self.meta())).collect()
    }

    /// [`insert`](Self::insert) of rows given as the fields they set (by
    /// field index), returning the rows as the caller may read them.
    pub async fn insert_rows(
        &self,
        model: ModelId,
        rows: Vec<Assignments>,
        action: &str,
    ) -> Result<Vec<Arc<Row>>, Error> {
        self.insert_records(model, rows, vec![], action).await
    }

    /// [`insert_rows`](Self::insert_rows) with what the host fills in per row.
    /// The caller needs no right to set those columns.
    pub async fn insert_records(
        &self,
        model: ModelId,
        rows: Vec<Assignments>,
        defaults: Vec<Assignments>,
        action: &str,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let ability = self.ability(model, action).await?;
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
            Box::pin(async move {
                let pk = &m.primary_key;
                let keys = s.insert_unchecked(&m, records).await?;

                // the rows as inserted must be rows the caller may create
                let inserted = key_filter(model, pk, keys.clone());
                let allowed = s.select_all(model, ability.narrow(Some(inserted.clone()))).await?;
                if allowed.len() != keys.len() {
                    if !atomic {
                        s.delete_matching(model, inserted).await?;
                    }

                    return Err(Error::forbidden(format!("Not allowed to {action} this `{}`", m.name)));
                }

                s.changed(model, ChangeKind::Insert, &keys);
                s.read_by_keys(model, keys_of(&allowed, pk), None).await
            })
        })
        .await
    }

    /// Inserts records of `m`; their primary keys.
    async fn insert_unchecked(&self, m: &ModelMeta, records: Vec<Expr>) -> Result<Vec<Vec<Value>>, Error> {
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
        let rows = self.delete_rows(model, filter, action, Matches::Any).await?;
        rows.iter().map(|r| r.to_json(self.meta())).collect()
    }

    /// [`delete`](Self::delete) of as many rows as `matches` says, returning
    /// them as the caller could read them before.
    pub async fn delete_rows(
        &self,
        model: ModelId,
        filter: Expr,
        action: &str,
        matches: Matches,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let ability = self.ability(model, action).await?;
        let filter = ability.narrow(Some(filter));
        let m = self.meta().model(model).clone();
        let action = action.to_string();
        let along = self.changes_after_delete(model).await;

        self.atomically(move |s, _| {
            Box::pin(async move {
                let pk = &m.primary_key;
                let targets = s.targets(&m, filter, &action, matches).await?;
                if targets.is_empty() {
                    return Ok(vec![]);
                }

                let keys = keys_of(&targets, pk);
                let before = s.read_by_keys(model, keys.clone(), None).await?;
                matches.check(before.len(), &m, &action)?;

                // the ability once more: the rows may have changed since
                s.delete_matching(model, ability.narrow(Some(key_filter(model, pk, keys.clone())))).await?;
                s.changed(model, ChangeKind::Delete, &keys);
                along.into_iter().for_each(|change| s.announce(change));
                Ok(before)
            })
        })
        .await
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
        let set = self.assignments(model, set)?;
        let update = Update { filter, set, defaults: vec![], action, matches: Matches::Any };
        let rows = self.update_rows(model, update).await?;
        rows.iter().map(|r| r.to_json(self.meta())).collect()
    }

    /// [`update`](Self::update) of as many rows as `matches` says, with the
    /// new values by field index. Returns the rows as the caller may read them.
    pub async fn update_rows(&self, model: ModelId, update: Update<'_>) -> Result<Vec<Arc<Row>>, Error> {
        let Update { filter, set, defaults, action, matches } = update;
        let ability = self.ability(model, action).await?;
        let m = self.meta().model(model).clone();
        let filter = ability.narrow(Some(filter));
        let partly_granted = grants_to_set(&m, &ability, &set)?;
        let assignments = [defaults, set].concat();
        let action = action.to_string();

        self.atomically(move |s, atomic| {
            let update = AllowedUpdate { model: m, ability, partly_granted, assignments, action, matches, atomic };
            Box::pin(async move { s.run_update(filter, &update).await })
        })
        .await
    }

    async fn run_update(&self, filter: Expr, update: &AllowedUpdate) -> Result<Vec<Arc<Row>>, Error> {
        let AllowedUpdate { model: m, matches, action, .. } = update;
        let before = self.targets(m, filter, action, *matches).await?;
        if before.is_empty() {
            return Ok(vec![]);
        }

        let keys = keys_of(&before, &m.primary_key);
        let by_key = key_filter(m.id, &m.primary_key, keys.clone());
        self.check_partly_granted(update, &by_key, keys.len()).await?;

        // what allows the write once more: the rows may have changed since
        let still_allowed = update.ability.narrow(Some(by_key));
        let granted = update.partly_granted.iter().map(|(_, granted)| granted.clone());
        let write = granted.chain([still_allowed.clone()]).collect();
        let updated = self.update_unchecked(m, filter::and(write), &update.assignments).await?;

        // every row, and as updated they must still be rows the caller may change
        if updated.len() != keys.len() || self.select_all(m.id, still_allowed).await?.len() != keys.len() {
            self.undo_update(update, &before, &updated).await?;
            return Err(Error::forbidden(format!("Not allowed to {action} this `{}` like that", m.name)));
        }

        let rows = self.read_by_keys(m.id, keys.clone(), None).await;
        if let Ok(rows) = &rows
            && let Err(refused) = matches.check(rows.len(), m, action)
        {
            self.undo_update(update, &before, &updated).await?;
            return Err(refused);
        }

        // the rows did change, even when reading them again failed
        self.changed(m.id, ChangeKind::Update, &keys);
        rows
    }

    /// The rows a write goes to, as many as `matches` says.
    async fn targets(&self, m: &ModelMeta, filter: Expr, action: &str, matches: Matches) -> Result<Vec<Row>, Error> {
        let targets = self.select_all(m.id, filter).await?;
        matches.check(targets.len(), m, action)?;
        Ok(targets)
    }

    /// Refuses to set a column that is not granted on all of the `count` rows
    /// matching `rows`.
    async fn check_partly_granted(&self, update: &AllowedUpdate, rows: &Expr, count: usize) -> Result<(), Error> {
        let m = &update.model;
        for (column, granted) in &update.partly_granted {
            let granted = filter::and(vec![rows.clone(), granted.clone()]);
            if self.select_all(m.id, granted).await?.len() != count {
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
            update.assignments.set(stmt::Projection::single(*index), value.clone());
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
    async fn undo_update(&self, update: &AllowedUpdate, before: &[Row], updated: &[Vec<Value>]) -> Result<(), Error> {
        if update.atomic {
            return Ok(());
        }

        let m = &update.model;
        let updated: HashSet<String> = updated.iter().map(|key| super::hkey(key)).collect();
        for row in before.iter().filter(|r| updated.contains(&r.hkey(&m.primary_key))) {
            let this = key_filter(m.id, &m.primary_key, vec![row.key(&m.primary_key)]);
            let old = |(index, _): &(usize, Expr)| (*index, Expr::Value(row.values[*index].clone()));
            let old: Assignments = update.assignments.iter().map(old).collect();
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
        self.announce(crate::pubsub::Change {
            model: self.shared.meta.model(model).name.clone(),
            rows: Some((kind, keys)),
        });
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
