//! Reading rows: whole selections with one statement if the planner can, else
//! level by level.

use std::collections::HashMap;
use std::sync::Arc;

use async_graphql::SelectionField;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Direction, Expr, Value};

use super::{ListArgs, Row, hkey, key_filter};
use crate::engine::Error;
use crate::engine::abilities::{ColumnAccess, Resolved};
use crate::engine::filter;
use crate::engine::plan::{PlanError, Select};
use crate::engine::session::Session;

/// How many rows are read at once where application filters have to judge all
/// that match.
const CHUNK: i64 = 5000;

impl Session {
    /// Reads the rows of `model` the caller may read, with the relations
    /// `selection` asks for.
    pub async fn read(
        &self,
        model: ModelId,
        args: ListArgs,
        selection: Option<&SelectionField<'_>>,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let action = self.shared.read_action.clone();
        self.read_as(model, args, selection, &action).await
    }

    /// [`read`](Self::read) under another action, e.g. a list query's.
    pub async fn read_as(
        &self,
        model: ModelId,
        args: ListArgs,
        selection: Option<&SelectionField<'_>>,
        action: &str,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let ability = self.ability(model, action).await?;
        let limit = ability.limit.for_client(args.limit, self.default_limit());
        let rows = self.read_page(model, ListArgs { limit, ..args }, selection, action).await?;
        Ok(rows.into_iter().map(Arc::new).collect())
    }

    /// The first row [`read_as`](Self::read_as) finds. The limits of
    /// abilities are for lists and don't apply.
    pub async fn read_first(
        &self,
        model: ModelId,
        args: ListArgs,
        selection: Option<&SelectionField<'_>>,
        action: &str,
    ) -> Result<Option<Arc<Row>>, Error> {
        let rows = self.read_page(model, ListArgs { limit: Some(1), ..args }, selection, action).await?;
        Ok(rows.into_iter().next().map(Arc::new))
    }

    /// The row that `filter` finds. An error when there are several.
    pub(crate) async fn read_only_one(
        &self,
        model: ModelId,
        filter: Expr,
        selection: Option<&SelectionField<'_>>,
        action: &str,
    ) -> Result<Option<Arc<Row>>, Error> {
        let args = ListArgs { filter: Some(filter), limit: Some(2), ..Default::default() };
        let mut rows = self.read_page(model, args, selection, action).await?;
        if rows.len() > 1 {
            return Err(Error::bad_request(
                "several rows have this key: their times differ by less than a millisecond",
            ));
        }

        Ok(rows.pop().map(Arc::new))
    }

    /// Reads the page of `args` with one statement if the planner can, else
    /// level by level. The application filters run afterwards, so the page gets
    /// shorter by the rows they drop.
    async fn read_page(
        &self,
        model: ModelId,
        args: ListArgs,
        selection: Option<&SelectionField<'_>>,
        action: &str,
    ) -> Result<Vec<Row>, Error> {
        self.note_reads(crate::engine::graphql::models_read(self.meta(), model, args.filter.as_ref(), selection));

        let Some(selection) = selection else {
            return self.read_level(model, args, action, false).await;
        };

        let unsupported = match self.read_planned(model, &args, selection, action).await {
            Ok(rows) => return Ok(rows),
            Err(PlanError::Failed(e)) => return Err(e),
            Err(PlanError::Unsupported(why)) => why,
        };

        // covers the level by level read
        let _fallback = crate::engine::telemetry::span!("rumble.plan.fallback", rumble.plan.reason = %unsupported);
        let mut rows = self.read_level(model, args, action, true).await?;
        Box::pin(self.attach(model, &mut rows, selection)).await?;
        Ok(rows)
    }

    /// Orders by primary key, so that rows read or locked one after the other
    /// always come in the same order.
    pub(super) fn key_order(&self, model: ModelId) -> impl Iterator<Item = (Expr, Direction)> {
        self.meta().model(model).key_columns().map(move |column| (column.path(model).into_stmt(), Direction::Asc))
    }

    /// Reads rows the caller may `action`, with their column masks and without
    /// their relations. For the host's own code, which may ask for more rows
    /// than clients get, unless a rule sets a limit.
    pub async fn find_rows(&self, model: ModelId, args: ListArgs, action: &str) -> Result<Vec<Row>, Error> {
        self.keep_current().await?;
        let ability = self.ability(model, action).await?;
        let limit = ability.limit.for_host(args.limit, self.default_limit());
        self.read_page(model, ListArgs { limit, ..args }, None, action).await
    }

    /// Rows of one model, filtered and masked, without their relations.
    async fn read_level(
        &self,
        model: ModelId,
        args: ListArgs,
        action: &str,
        is_for_answer: bool,
    ) -> Result<Vec<Row>, Error> {
        let ability = self.ability(model, action).await?;
        let args = ListArgs { filter: Some(ability.narrow(args.filter)), ..args };
        let rows =
            self.select(model, Select { args, mask: ability.mask(), is_for_answer, ..Default::default() }).await?;
        let mut rows = self.app_filter_unmasked(model, action, rows).await?;
        self.mask(model, &ability, &mut rows).await?;
        Ok(rows)
    }

    /// Reads rows by primary key, e.g. the rows a mutation returned. No limit
    /// applies: those are for lists.
    pub async fn read_by_keys(
        &self,
        model: ModelId,
        keys: Vec<Vec<Value>>,
        selection: Option<&SelectionField<'_>>,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let pk = self.meta().model(model).primary_key.clone();
        let args = ListArgs { filter: Some(key_filter(model, &pk, keys.clone())), ..Default::default() };

        let rows = self.read_page(model, args, selection, &self.shared.read_action).await?;

        // keep the order the keys came in
        let by_key: HashMap<String, Arc<Row>> = rows.into_iter().map(|r| (r.hkey(&pk), Arc::new(r))).collect();
        Ok(keys.iter().filter_map(|k| by_key.get(&hkey(k)).cloned()).collect())
    }

    /// [`read_by_keys`](Self::read_by_keys) for the rows a host resolver
    /// answers with. Those the request deleted are shown as they were.
    pub async fn read_returned(
        &self,
        model: ModelId,
        keys: Vec<Vec<Value>>,
        selection: &SelectionField<'_>,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let rows = self.read_by_keys(model, keys.clone(), Some(selection)).await?;
        if rows.len() == keys.len() {
            return Ok(rows);
        }

        let pk = &self.meta().model(model).primary_key;
        let mut by_key: HashMap<String, Arc<Row>> = rows.into_iter().map(|r| (r.hkey(pk), r)).collect();
        let gone = keys.iter().map(|key| hkey(key)).filter(|key| !by_key.contains_key(key));
        let mut deleted: Vec<Row> = gone.filter_map(|key| self.deleted(model, &key)).collect();
        self.attach(model, &mut deleted, selection).await?;
        by_key.extend(deleted.into_iter().map(|row| (row.hkey(pk), Arc::new(row))));

        Ok(keys.iter().filter_map(|key| by_key.get(&hkey(key)).cloned()).collect())
    }

    /// The primary key of `json` (a row returned by a host resolver).
    pub fn key_of_json(&self, model: ModelId, json: &serde_json::Value) -> Result<Vec<Value>, Error> {
        let m = self.meta().model(model);

        m.key_columns()
            .map(|c| {
                let v = match json {
                    serde_json::Value::Object(o) => o.get(&c.name).ok_or_else(|| {
                        Error::new(format!("a `{}` row returned by a resolver has no `{}`", m.name, c.name))
                    })?,
                    // a bare primary key value
                    v if m.primary_key.len() == 1 => v,
                    _ => return Err(Error::new("expected an object")),
                };

                c.from_json(self.meta(), v)
            })
            .collect()
    }

    /// Counts the rows matching `filter` that the rules let the caller
    /// `action`. Application filters have no say, as they would have to read
    /// all of these rows.
    pub async fn count(&self, model: ModelId, filter: Option<Expr>, action: Option<&str>) -> Result<u64, Error> {
        let action = action.unwrap_or(&self.shared.read_action);
        self.note_reads(crate::engine::graphql::models_read(self.meta(), model, filter.as_ref(), None));

        let filter = self.ability(model, action).await?.narrow(filter);
        if filter::is_never(&filter) {
            return Ok(0);
        }

        self.count_matching(model, filter).await
    }

    /// Counts the rows of a list the caller may `action`, no more than its
    /// `limit`.
    pub async fn count_rows(&self, model: ModelId, args: ListArgs, action: &str) -> Result<u64, Error> {
        self.keep_current().await?;
        let size = |n: i64| u64::try_from(n).unwrap_or(0);
        let found = self.count(model, args.filter, Some(action)).await?;
        let left = found.saturating_sub(args.offset.map_or(0, size));
        Ok(args.limit.map_or(left, |limit| left.min(size(limit))))
    }

    /// The keys of the rows matching `filter` that the application filters
    /// keep, which takes reading the rows.
    pub(crate) async fn kept_keys(&self, model: ModelId, filter: Expr, action: &str) -> Result<Vec<Vec<Value>>, Error> {
        self.note_reads(crate::engine::graphql::models_read(self.meta(), model, Some(&filter), None));

        let pk = &self.meta().model(model).primary_key;
        let order = self.key_order(model).collect();
        let mut args = ListArgs { filter: Some(filter), order, limit: Some(CHUNK), offset: Some(0) };
        let mut keys = Vec::new();
        loop {
            let rows = self.select(model, Select { args: args.clone(), ..Default::default() }).await?;
            let found = rows.len();
            let kept = self.app_filter_unmasked(model, action, rows).await?;
            keys.extend(kept.iter().map(|row| row.key(pk)));

            if (found as i64) < CHUNK {
                return Ok(keys);
            }

            args.offset = args.offset.map(|offset| offset + CHUNK);
        }
    }

    /// Marks the columns each row may not show.
    pub(super) async fn mask(&self, model: ModelId, ability: &Resolved, rows: &mut [Row]) -> Result<(), Error> {
        let ColumnAccess::Masked(mask) = &ability.columns else {
            return Ok(());
        };

        // the statement that read them may have told already
        if rows.iter().all(|row| row.hidden.is_some()) {
            return Ok(());
        }

        let pk = self.meta().model(model).primary_key.clone();
        let mut by_key: HashMap<String, Vec<usize>> = HashMap::new();
        let mut keys: Vec<Vec<Value>> = Vec::new();
        for (i, row) in rows.iter_mut().enumerate() {
            row.hidden = Some(mask.hidden_outside_groups());

            let entry = by_key.entry(row.hkey(&pk)).or_default();
            if entry.is_empty() {
                keys.push(row.key(&pk));
            }

            entry.push(i);
        }

        for group in &mask.groups {
            let filter = filter::and(vec![key_filter(model, &pk, keys.clone()), group.rows.clone()]);
            for matched in self.select_all(model, filter).await? {
                for i in by_key.get(&matched.hkey(&pk)).into_iter().flatten() {
                    group.uncover(rows[*i].hidden.as_mut().unwrap());
                }
            }
        }

        Ok(())
    }
}
