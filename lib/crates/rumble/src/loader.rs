//! Reading rows: ability filters, limits, column masks and the relations a
//! GraphQL selection asks for, loaded one query per relation level.

use std::collections::HashMap;
use std::sync::Arc;

use async_graphql::{SelectionField, Value as Gql};
use toasty::Executor;
use toasty_core::driver::Rows;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{
    self, Direction, Expr, Limit, LimitOffset, OrderBy, OrderByExpr, Path, Query, Returning, Statement, Value,
};

use crate::Error;
use crate::abilities::{ColumnAccess, Resolved};
use crate::filter;
use crate::meta::{Meta, RelationMeta};
use crate::session::Session;
use crate::value::from_gql;
use crate::where_input;

/// A loaded row with the relations its selection asked for.
#[derive(Debug, Clone)]
pub struct Row {
    pub model: ModelId,

    /// By Toasty field index; relation fields are `Null`.
    pub values: Vec<Value>,

    /// By field index: the caller may not see this column on this row.
    pub hidden: Option<Vec<bool>>,

    /// Loaded relations by response key (alias or field name).
    pub related: HashMap<String, Related>,
}

#[derive(Debug, Clone)]
pub enum Related {
    One(Option<Arc<Row>>),
    Many(Vec<Arc<Row>>),
}

/// A row or its changes, from the host.
type JsonRow = serde_json::Map<String, serde_json::Value>;

/// New values by field index.
pub type Assignments = Vec<(usize, Expr)>;

impl Row {
    pub fn is_hidden(&self, index: usize) -> bool {
        self.hidden.as_ref().is_some_and(|h| h[index])
    }

    pub fn key(&self, fields: &[usize]) -> Vec<Value> {
        fields.iter().map(|f| self.values[*f].clone()).collect()
    }

    /// The key as a hashable string.
    pub fn hkey(&self, fields: &[usize]) -> String {
        hkey(&self.key(fields))
    }

    /// The row as a JSON object of its visible columns; hidden columns are
    /// left out.
    pub fn to_json(&self, meta: &Meta) -> serde_json::Value {
        let m = meta.model(self.model);
        let mut out = serde_json::Map::new();
        for c in &m.columns {
            if self.is_hidden(c.index) {
                continue;
            }

            out.insert(c.name.clone(), c.to_json(&self.values[c.index]));
        }

        serde_json::Value::Object(out)
    }
}

/// Sorting, paging and filtering asked for by the caller.
#[derive(Debug, Clone, Default)]
pub struct ListArgs {
    pub filter: Option<Expr>,

    /// Sort keys, first one first.
    pub order: Vec<(Expr, Direction)>,

    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

impl Session {
    /// Reads list arguments from a client, guarding `where` and `orderBy`
    /// so they only see what the caller may read.
    pub async fn list_args(
        &self,
        model: ModelId,
        args: &[(async_graphql::Name, Gql)],
        action: Option<&str>,
    ) -> Result<ListArgs, Error> {
        let meta = self.inner.meta.clone();
        let mut out = ListArgs::default();
        // client filters and sorting only see what the requester may read:
        // the listed model with the action it is read with, related models
        // with the read action
        let mut models = std::collections::HashSet::new();
        for (name, value) in args {
            match (name.as_str(), value) {
                (_, Gql::Null) => {}
                ("where", _) => {
                    models.insert(model);
                    where_input::models_used(&meta, model, value, &mut models);
                }
                ("orderBy" | "search", _) => {
                    models.insert(model);
                }
                _ => {}
            }
        }

        let mut abilities = HashMap::new();
        for m in models {
            let a = match action {
                Some(a) if m == model => a,
                _ => self.inner.read_action.as_str(),
            };

            abilities.insert(m, self.ability(m, a).await?);
        }

        let mut hidden = HashMap::new();
        if self.is_ai() {
            for m in abilities.keys() {
                if let Some(Some(columns)) = self.inner.abilities.ai_hidden.get(m) {
                    hidden.insert(*m, columns.clone());
                }
            }
        }

        let guard = where_input::Guard { abilities, hidden };
        let m = meta.model(model);
        for (name, value) in args {
            if matches!(value, Gql::Null) {
                continue;
            }

            match name.as_str() {
                "where" => out.filter = Some(where_input::to_guarded_expr(&meta, model, value, &guard)?),
                "orderBy" => {
                    if let Gql::Object(fields) = value {
                        for (col, dir) in fields {
                            let Some(c) = m.column(col.as_str()) else {
                                return Err(Error::new(format!("cannot order by `{col}`")));
                            };

                            let dir = match dir {
                                Gql::Enum(e) if e.as_str() == "desc" => Direction::Desc,
                                Gql::String(s) if s == "desc" => Direction::Desc,
                                Gql::Null => continue,
                                _ => Direction::Asc,
                            };

                            guard.usable(model, &meta, c.index, "sort")?;

                            match guard.visible(model, c.index) {
                                Expr::Value(Value::Bool(true)) => {
                                    out.order.push((Path::field(model, c.index).into_stmt(), dir))
                                }
                                // no row exposes it: sorting by it changes nothing
                                Expr::Value(Value::Bool(false)) => {}
                                _ => {
                                    return Err(Error::new(format!(
                                        "cannot sort by `{col}`: it is readable on some rows only"
                                    )));
                                }
                            }
                        }
                    }
                }
                "limit" => out.limit = int(value),
                "offset" => out.offset = int(value),
                "search" => self.search(model, value, &guard, &mut out).await?,
                _ => {}
            }
        }

        Ok(out)
    }

    /// Narrows to rows similar to the search term, closest last in the sort
    /// order (after the client's `orderBy`). Searches only columns the caller
    /// may read on every row: one only some rows expose would tell whether a
    /// hidden value matches.
    async fn search(
        &self,
        model: ModelId,
        input: &Gql,
        guard: &where_input::Guard,
        out: &mut ListArgs,
    ) -> Result<(), Error> {
        let Some(server) = self.inner.search.get(&model) else {
            return Ok(());
        };

        let Gql::Object(input) = input else { return Ok(()) };
        let term = match input.get("term") {
            Some(Gql::String(t)) if !t.is_empty() => t.clone(),
            _ => return Ok(()),
        };

        let m = self.meta().model(model);
        let requested: Option<Vec<String>> = match input.get("fields") {
            Some(Gql::List(items)) => Some(
                items
                    .iter()
                    .filter_map(|v| match v {
                        Gql::Enum(e) => Some(e.to_string()),
                        Gql::String(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        };

        let columns: Vec<usize> = server
            .iter()
            .copied()
            .filter(|c| requested.as_ref().is_none_or(|r| r.contains(&m.columns[*c].name)))
            .filter(|c| matches!(guard.visible(model, *c), Expr::Value(Value::Bool(true))))
            .collect();

        let matches = columns.iter().map(|c| crate::sql_bridge::trigram_match(Path::field(model, *c), &term)).collect();
        // nothing the caller may search: no row matches, rather than every one
        let matches = filter::or(matches);
        out.filter = Some(match out.filter.take() {
            Some(f) => filter::and(vec![f, matches]),
            None => matches,
        });

        let paths = columns.iter().map(|c| Path::field(model, *c)).collect();
        if let Some(distance) = crate::sql_bridge::trigram_distance(paths, &term) {
            out.order.push((distance, Direction::Asc));
        }

        self.prepare_search().await;
        Ok(())
    }

    /// Installs pg_trgm and sets the similarity threshold, once.
    async fn prepare_search(&self) {
        let inner = &self.inner;
        inner
            .search_ready
            .get_or_init(|| async {
                let mut db = inner.db.clone();
                // may fail without the privilege; then it has to be installed already
                let _ = toasty::sql::statement("CREATE EXTENSION IF NOT EXISTS pg_trgm").exec(&mut db).await;
                if let Some(t) = inner.search_threshold {
                    // new connections pick it up; the current one right away
                    let _ = toasty::sql::statement(format!(
                        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET pg_trgm.similarity_threshold = {t}', current_database()); END $$"
                    ))
                    .exec(&mut db)
                    .await;

                    let _ = toasty::sql::statement(format!("SET pg_trgm.similarity_threshold = {t}"))
                        .exec(&mut db)
                        .await;
                }
            })
            .await;
    }
}

fn int(v: &Gql) -> Option<i64> {
    match v {
        Gql::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// The limit of a list read: an explicit limit wins unless the ability allows
/// less; otherwise the default limit caps the ability limit.
pub fn resolve_limit(ability: Option<i64>, explicit: Option<i64>, default: Option<i64>) -> Option<i64> {
    if let Some(e) = explicit
        && ability.is_none_or(|a| a >= e)
    {
        return Some(e);
    }

    if let Some(d) = default
        && ability.is_none_or(|a| a > d)
    {
        return Some(d);
    }

    ability
}

/// A key as changes name it (see [`crate::pubsub::key_text`]).
pub fn key_text(values: &[Value]) -> String {
    crate::pubsub::key_text(&values.iter().map(crate::value::to_json).collect::<Vec<_>>())
}

/// Toasty values are not `Hash`; keys are compared by their debug form.
pub fn hkey(values: &[Value]) -> String {
    format!("{values:?}")
}

/// A filter matching the rows whose `fields` equal one of `keys`.
pub fn key_filter(model: ModelId, fields: &[usize], keys: Vec<Vec<Value>>) -> Expr {
    if fields.len() == 1 {
        let values = keys.into_iter().map(|mut k| k.remove(0)).collect();
        return filter::in_list(Path::field(model, fields[0]), values);
    }

    filter::or(
        keys.into_iter()
            .map(|key| {
                filter::and(
                    fields.iter().zip(key).map(|(f, v)| Expr::eq(Path::field(model, *f).into_stmt(), v)).collect(),
                )
            })
            .collect(),
    )
}

impl Session {
    /// Runs a select and returns the raw records.
    pub(crate) async fn select(
        &self,
        model: ModelId,
        filter: Expr,
        order: &[(Expr, Direction)],
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Row>, Error> {
        if matches!(filter, Expr::Value(Value::Bool(false))) || limit == Some(0) {
            return Ok(vec![]);
        }

        let mut query = Query::new_select(model, filter);
        query.single = false;

        if !order.is_empty() {
            query.order_by = Some(OrderBy {
                exprs: order.iter().map(|(e, d)| OrderByExpr { expr: e.clone(), order: Some(*d) }).collect(),
            });
        }

        if limit.is_some() || offset.is_some() {
            query.limit = Some(Limit::Offset(LimitOffset {
                limit: Expr::Value(Value::I64(limit.unwrap_or(i64::MAX))),
                offset: offset.map(|o| Expr::Value(Value::I64(o))),
            }));
        }

        let values = self.exec(Statement::Query(query)).await?;
        let field_count = self.meta().model(model).field_count;

        values
            .into_iter()
            .map(|v| match v {
                Value::Record(r) => {
                    let mut values: Vec<Value> = r.fields.into_iter().collect();
                    values.resize(field_count, Value::Null);
                    Ok(Row { model, values, hidden: None, related: HashMap::new() })
                }
                other => Err(Error::new(format!("expected a record, got {other:?}"))),
            })
            .collect()
    }

    pub(crate) async fn exec(&self, mut statement: Statement) -> Result<Vec<Value>, Error> {
        filter::ask_for_null_rows(self.meta(), &mut statement);

        let mut db = self.db();
        let response = db.exec_untyped(statement).await?;

        Ok(match response.values {
            Rows::Stream(stream) => stream.collect().await?,
            Rows::Value(Value::List(values)) => values,
            Rows::Value(v) => vec![v],
            Rows::Count(n) => vec![Value::U64(n)],
        })
    }

    /// Announces a write of these rows of `model` to query subscriptions.
    pub(crate) fn changed(&self, model: ModelId, kind: crate::pubsub::ChangeKind, keys: &[Vec<Value>]) {
        let keys = keys.iter().map(|k| key_text(k)).collect();
        self.announce(crate::pubsub::Change {
            model: self.inner.meta.model(model).name.clone(),
            rows: Some((kind, keys)),
        });
    }

    /// Counts the rows matching `filter` that the caller may read.
    pub async fn count(&self, model: ModelId, filter: Option<Expr>, action: Option<&str>) -> Result<u64, Error> {
        let action = action.unwrap_or(&self.inner.read_action).to_string();
        let ability = self.ability(model, &action).await?;
        let filter = filter::and(vec![filter.unwrap_or_else(filter::always), ability.filter.clone()]);
        if matches!(filter, Expr::Value(Value::Bool(false))) {
            return Ok(0);
        }

        let mut query = Query::new_select(model, filter);
        let select = query.body.as_select_mut_unwrap();
        select.returning = Returning::Project(Expr::count_star());
        select.group_by = Some(stmt::GroupBy::implicit());
        query.single = true;

        let values = self.exec(Statement::Query(query)).await?;
        let n = match values.into_iter().next() {
            Some(Value::U64(n)) => n,
            Some(Value::I64(n)) => n as u64,
            Some(Value::Record(r)) => match r.fields.into_iter().next() {
                Some(Value::U64(n)) => n,
                Some(Value::I64(n)) => n as u64,
                other => return Err(Error::new(format!("unexpected count {other:?}"))),
            },
            None => 0,
            other => return Err(Error::new(format!("unexpected count {other:?}"))),
        };

        Ok(n)
    }

    /// Reads the rows of `model` the caller may read, with the relations
    /// `selection` asks for.
    pub async fn read(
        &self,
        model: ModelId,
        args: ListArgs,
        single: bool,
        selection: Option<&SelectionField<'_>>,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let action = self.inner.read_action.clone();
        self.read_as(model, args, single, selection, &action).await
    }

    /// [`read`](Self::read) under another action, e.g. a list query's.
    pub async fn read_as(
        &self,
        model: ModelId,
        args: ListArgs,
        single: bool,
        selection: Option<&SelectionField<'_>>,
        action: &str,
    ) -> Result<Vec<Arc<Row>>, Error> {
        // covers the level by level read when the planner can't
        let mut _fallback = None;
        if let Some(selection) = selection {
            match self.read_planned(model, &args, single, selection, action).await {
                Ok(rows) => return Ok(rows.into_iter().map(Arc::new).collect()),
                Err(crate::plan::PlanError::Failed(e)) => return Err(e),
                Err(crate::plan::PlanError::Unsupported(why)) => {
                    _fallback = Some(crate::telemetry::span!("rumble.plan.fallback", rumble.plan.reason = %why));
                }
            }
        }

        let ability = self.ability(model, action).await?;
        let filter = filter::and(vec![args.filter.clone().unwrap_or_else(filter::always), ability.filter.clone()]);
        let limit = if single { Some(1) } else { resolve_limit(ability.limit, args.limit, self.inner.default_limit) };
        let rows = self.select(model, filter, &args.order, limit, args.offset).await?;
        let mut rows = self.app_filter(model, action, rows).await?;
        self.mask(model, &ability, &mut rows).await?;

        if let Some(selection) = selection {
            Box::pin(self.attach(model, &mut rows, selection)).await?;
        }

        Ok(rows.into_iter().map(Arc::new).collect())
    }

    /// Runs the application level filters of `model` and `action`. Each gets
    /// every row; a row stays if any filter keeps it.
    pub(crate) async fn app_filter(&self, model: ModelId, action: &str, rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        let Some(keep) = self.app_filter_keep(model, action, &rows).await? else {
            return Ok(rows);
        };

        Ok(rows.into_iter().zip(keep).filter_map(|(r, k)| k.then_some(r)).collect())
    }

    /// Which rows the application level filters keep; `None` without filters.
    pub(crate) async fn app_filter_keep(
        &self,
        model: ModelId,
        action: &str,
        rows: &[Row],
    ) -> Result<Option<Vec<bool>>, Error> {
        let Some(filters) = self.inner.abilities.app_filters.get(&(model, action.to_string())) else {
            return Ok(None);
        };

        self.context_dependent();

        let span = crate::telemetry::span!(
            "rumble.filters.apply",
            rumble.table = self.meta().model(model).name.as_str(),
            rumble.action = action,
            rumble.filters.total = rows.len(),
            rumble.filters.allowed = tracing::field::Empty,
        );

        let input = crate::abilities::FilterRows { rows: rows.to_vec().into(), meta: self.inner.meta.clone() };
        let answers = tracing::Instrument::instrument(
            futures_util::future::join_all(filters.iter().map(|f| f(self.ctx(), input.clone()))),
            span.clone(),
        )
        .await;

        let mut keep = vec![false; rows.len()];
        for answer in answers {
            let answer = answer.inspect_err(|e| crate::telemetry::fail(&span, e.message()))?;
            for i in answer {
                if let Some(k) = keep.get_mut(i) {
                    *k = true;
                }
            }
        }

        span.record("rumble.filters.allowed", keep.iter().filter(|k| **k).count());
        Ok(Some(keep))
    }

    /// Marks the columns each row may not show.
    async fn mask(&self, model: ModelId, ability: &Resolved, rows: &mut [Row]) -> Result<(), Error> {
        let ColumnAccess::Masked(mask) = &ability.columns else {
            return Ok(());
        };

        if rows.is_empty() {
            return Ok(());
        }

        let pk = self.meta().model(model).primary_key.clone();
        let mut by_key: HashMap<String, Vec<usize>> = HashMap::new();
        let mut keys: Vec<Vec<Value>> = Vec::new();
        for (i, row) in rows.iter_mut().enumerate() {
            row.hidden = Some(mask.guaranteed.iter().map(|v| !v).collect());

            let entry = by_key.entry(row.hkey(&pk)).or_default();
            if entry.is_empty() {
                keys.push(row.key(&pk));
            }

            entry.push(i);
        }

        for (group_filter, columns) in &mask.groups {
            let keys = keys.clone();
            let filter = filter::and(vec![key_filter(model, &pk, keys), group_filter.clone()]);
            let matched = self.select(model, filter, &[], None, None).await?;
            for m in matched {
                for i in by_key.get(&m.hkey(&pk)).into_iter().flatten() {
                    let hidden = rows[*i].hidden.as_mut().unwrap();
                    for c in columns {
                        hidden[*c] = false;
                    }
                }
            }
        }

        Ok(())
    }

    /// Loads the relations `selection` asks for onto `rows`.
    async fn attach(&self, model: ModelId, rows: &mut [Row], selection: &SelectionField<'_>) -> Result<(), Error> {
        if rows.is_empty() {
            return Ok(());
        }

        let meta = self.inner.meta.clone();
        let m = meta.model(model);
        for child in selection.selection_set() {
            let Some(relation) = m.relation(child.name()) else {
                continue;
            };

            let key = child.alias().unwrap_or(child.name()).to_string();
            let arguments = child.arguments().map_err(|e| Error::new(e.message))?;
            let args = self.list_args(relation.target, &arguments, None).await?;
            self.load_relation(relation, rows, &key, args, &child).await?;
        }

        Ok(())
    }

    pub(crate) async fn load_relation(
        &self,
        relation: &RelationMeta,
        rows: &mut [Row],
        key: &str,
        args: ListArgs,
        child: &SelectionField<'_>,
    ) -> Result<(), Error> {
        // rows hiding the columns a relation joins on must not reveal it
        let visible = |row: &Row| !relation.source_fields.iter().any(|f| row.is_hidden(*f));
        let mut keys: Vec<Vec<Value>> = rows
            .iter()
            .filter(|r| visible(r))
            .map(|r| r.key(&relation.source_fields))
            .filter(|k| !k.iter().any(|v| matches!(v, Value::Null)))
            .collect();

        let mut seen = std::collections::HashSet::new();
        keys.retain(|k| seen.insert(hkey(k)));

        let ability = self.ability(relation.target, &self.inner.read_action).await?;
        let children = if keys.is_empty() {
            vec![]
        } else {
            // related rows only belong to a row if they expose the columns
            // the relation joins on
            let joined =
                filter::and(relation.target_fields.iter().map(|f| where_input::visible(&ability, *f)).collect());

            let filter = filter::and(vec![
                key_filter(relation.target, &relation.target_fields, keys),
                args.filter.clone().unwrap_or_else(filter::always),
                ability.filter.clone(),
                joined,
                relation.rows(),
            ]);

            self.select(relation.target, filter, &args.order, None, None).await?
        };

        let mut children = self.app_filter(relation.target, &self.inner.read_action, children).await?;
        self.mask(relation.target, &ability, &mut children).await?;
        Box::pin(self.attach(relation.target, &mut children, child)).await?;

        let mut grouped: HashMap<String, Vec<Arc<Row>>> = HashMap::new();
        for c in children {
            grouped.entry(c.hkey(&relation.target_fields)).or_default().push(Arc::new(c));
        }

        let limit = resolve_limit(ability.limit, args.limit, self.inner.default_limit);
        let offset = args.offset.unwrap_or(0).max(0) as usize;
        for row in rows.iter_mut() {
            let group = if visible(row) {
                grouped.get(&row.hkey(&relation.source_fields)).cloned().unwrap_or_default()
            } else {
                vec![]
            };

            let related = if relation.many {
                let it = group.into_iter().skip(offset);

                Related::Many(match limit {
                    Some(l) => it.take(l.max(0) as usize).collect(),
                    None => it.collect(),
                })
            } else {
                Related::One(group.into_iter().next())
            };

            row.related.insert(key.to_string(), related);
        }

        Ok(())
    }

    /// Reads rows by primary key, e.g. the rows a mutation returned.
    pub async fn read_by_keys(
        &self,
        model: ModelId,
        keys: Vec<Vec<Value>>,
        selection: Option<&SelectionField<'_>>,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let pk = self.meta().model(model).primary_key.clone();
        let rows = self
            .read(
                model,
                ListArgs {
                    filter: Some(key_filter(model, &pk, keys.clone())),
                    limit: Some(i64::MAX),
                    ..Default::default()
                },
                false,
                selection,
            )
            .await?;

        // keep the order the keys came in
        let by_key: HashMap<String, Arc<Row>> = rows.into_iter().map(|r| (r.hkey(&pk), r)).collect();
        Ok(keys.iter().filter_map(|k| by_key.get(&hkey(k)).cloned()).collect())
    }

    /// The primary key of `json` (a row returned by a host resolver).
    pub fn key_of_json(&self, model: ModelId, json: &serde_json::Value) -> Result<Vec<Value>, Error> {
        let m = self.meta().model(model);

        m.primary_key
            .iter()
            .map(|f| {
                let c = m.column_by_index(*f).unwrap();
                let v = match json {
                    serde_json::Value::Object(o) => o.get(&c.name).ok_or_else(|| {
                        Error::new(format!("a `{}` row returned by a resolver has no `{}`", m.name, c.name))
                    })?,
                    // a bare primary key value
                    v if m.primary_key.len() == 1 => v,
                    _ => return Err(Error::new("expected an object")),
                };

                c.from_json(v)
            })
            .collect()
    }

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
        Ok(rows.iter().map(|r| r.to_json(self.meta())).collect())
    }

    /// A JSON row as the fields it sets, by field index.
    fn assignments(&self, model: ModelId, row: &JsonRow) -> Result<Assignments, Error> {
        let m = self.meta().model(model);

        row.iter()
            .map(|(name, value)| {
                let c = m.column(name).ok_or_else(|| Error::new(format!("unknown column `{name}` on `{}`", m.name)))?;
                Ok((c.index, Expr::Value(c.from_json(value)?)))
            })
            .collect()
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
        if ability.blocked {
            return Err(Error::forbidden(format!("Not allowed to {action} `{}`", self.meta().model(model).name)));
        }

        let m = self.meta().model(model).clone();
        let mut records = Vec::with_capacity(rows.len());
        let mut defaults = defaults.into_iter();
        for row in rows {
            let mut fields = vec![Expr::Default; m.field_count];
            for (index, value) in defaults.next().unwrap_or_default() {
                fields[index] = value;
            }

            for (index, value) in row {
                let c = m
                    .column_by_index(index)
                    .ok_or_else(|| Error::new(format!("field {index} of `{}` is not a column", m.name)))?;

                if !matches!(where_input::visible(&ability, c.index), Expr::Value(Value::Bool(true))) {
                    return Err(Error::forbidden(format!("Not allowed to set `{}` of `{}`", c.name, m.name)));
                }

                fields[c.index] = value;
            }

            records.push(Expr::record_from_vec(fields));
        }

        if records.is_empty() {
            return Ok(vec![]);
        }

        let action = action.to_string();

        self.atomically(move |s, atomic| {
            Box::pin(async move {
                let insert = stmt::Insert {
                    target: stmt::InsertTarget::Model(model),
                    source: Query::values(stmt::Values::new(records)),
                    upsert: None,
                    returning: Some(stmt::Returning::Model { include: vec![] }),
                };

                let inserted = s.exec(Statement::Insert(insert)).await?;
                let keys: Vec<Vec<Value>> = inserted
                    .into_iter()
                    .map(|v| match v {
                        Value::Record(r) => Ok(m.primary_key.iter().map(|i| r.fields[*i].clone()).collect()),
                        other => Err(Error::new(format!("expected a record, got {other:?}"))),
                    })
                    .collect::<Result<_, _>>()?;

                // the rows as inserted must be rows the caller may create
                let allowed =
                    filter::and(vec![key_filter(model, &m.primary_key, keys.clone()), ability.filter.clone()]);

                let matching = s.select(model, allowed, &[], None, None).await?;
                if matching.len() != keys.len() {
                    if !atomic {
                        s.delete_matching(model, key_filter(model, &m.primary_key, keys)).await?;
                    }

                    return Err(Error::forbidden(format!("Not allowed to {action} this `{}`", m.name)));
                }

                s.changed(model, crate::pubsub::ChangeKind::Insert, &keys);

                let keys = matching.iter().map(|r| r.key(&m.primary_key)).collect();
                s.read_by_keys(model, keys, None).await
            })
        })
        .await
    }

    /// Deletes the rows matching `filter` the caller may `action` (usually
    /// `delete`), returning them as they were.
    pub async fn delete(&self, model: ModelId, filter: Expr, action: &str) -> Result<Vec<serde_json::Value>, Error> {
        let rows = self.delete_rows(model, filter, action).await?;
        Ok(rows.iter().map(|r| r.to_json(self.meta())).collect())
    }

    /// [`delete`](Self::delete), returning the rows as the caller could
    /// read them before.
    pub async fn delete_rows(&self, model: ModelId, filter: Expr, action: &str) -> Result<Vec<Arc<Row>>, Error> {
        let ability = self.ability(model, action).await?;
        let filter = filter::and(vec![filter, ability.filter.clone()]);
        let pk = self.meta().model(model).primary_key.clone();

        self.atomically(move |s, _| {
            Box::pin(async move {
                let targets = s.select(model, filter, &[], None, None).await?;
                if targets.is_empty() {
                    return Ok(vec![]);
                }

                let keys: Vec<Vec<Value>> = targets.iter().map(|r| r.key(&pk)).collect();
                let before = s.read_by_keys(model, keys.clone(), None).await?;
                // the ability once more: the rows may have changed since
                let write = filter::and(vec![key_filter(model, &pk, keys.clone()), ability.filter.clone()]);
                s.delete_matching(model, write).await?;
                s.changed(model, crate::pubsub::ChangeKind::Delete, &keys);
                Ok(before)
            })
        })
        .await
    }

    /// Deletes the rows matching `filter`, without any checks.
    async fn delete_matching(&self, model: ModelId, filter: Expr) -> Result<(), Error> {
        if !self.inner.foreign_keys_decide {
            self.exec(Statement::Delete(Query::new_select(model, filter).delete())).await?;
            return Ok(());
        }

        let statement = match self.delete_statement(model, &filter)? {
            Some(statement) => statement,
            // a condition SQL can't express: by key
            None => {
                let pk = &self.meta().model(model).primary_key;
                let rows = self.select(model, filter, &[], None, None).await?;
                if rows.is_empty() {
                    return Ok(());
                }

                let keys = rows.iter().map(|r| r.key(pk)).collect();
                let by_key = self.delete_statement(model, &key_filter(model, pk, keys))?;
                by_key.ok_or_else(|| Error::new("the keys of the rows to delete can't be written as SQL"))?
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
        let rows = self.update_records(model, filter, self.assignments(model, set)?, vec![], action).await?;
        Ok(rows.iter().map(|r| r.to_json(self.meta())).collect())
    }

    /// [`update`](Self::update) with the new values by field index,
    /// returning the rows as the caller may read them.
    pub async fn update_rows(
        &self,
        model: ModelId,
        filter: Expr,
        set: Assignments,
        action: &str,
    ) -> Result<Vec<Arc<Row>>, Error> {
        self.update_records(model, filter, set, vec![], action).await
    }

    /// [`update_rows`](Self::update_rows) with what the host fills in. The
    /// caller needs no right to set those columns.
    pub async fn update_records(
        &self,
        model: ModelId,
        filter: Expr,
        set: Assignments,
        defaults: Assignments,
        action: &str,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let ability = self.ability(model, action).await?;
        let m = self.meta().model(model).clone();
        let mut assignments = defaults;
        let mut settable = Vec::with_capacity(set.len());
        for (index, value) in set {
            let c = m
                .column_by_index(index)
                .ok_or_else(|| Error::new(format!("field {index} of `{}` is not a column", m.name)))?;

            let name = c.name.clone();
            if m.primary_key.contains(&c.index) {
                // the rows are found again by their keys afterwards
                return Err(Error::bad_request(format!(
                    "`{name}` is the primary key of `{}`: update can't change it",
                    m.name
                )));
            }

            match where_input::visible(&ability, c.index) {
                Expr::Value(Value::Bool(true)) => {}
                Expr::Value(Value::Bool(false)) => {
                    return Err(Error::forbidden(format!("Not allowed to set `{name}` of `{}`", m.name)));
                }
                // granted on some rows: every changed row must be one of them
                v => settable.push((name, v)),
            }

            assignments.push((c.index, value));
        }

        let filter = filter::and(vec![filter, ability.filter.clone()]);
        let action = action.to_string();

        self.atomically(move |s, atomic| {
            Box::pin(async move {
                let pk = m.primary_key.clone();
                let targets = s.select(model, filter, &[], None, None).await?;
                if targets.is_empty() {
                    return Ok(vec![]);
                }

                let keys: Vec<Vec<Value>> = targets.iter().map(|r| r.key(&pk)).collect();
                for (name, visible) in settable {
                    let granted = filter::and(vec![key_filter(model, &pk, keys.clone()), visible]);
                    if s.select(model, granted, &[], None, None).await?.len() != keys.len() {
                        return Err(Error::forbidden(format!("Not allowed to set `{name}` of `{}`", m.name)));
                    }
                }

                // the ability once more: the rows may have changed since
                let write = filter::and(vec![key_filter(model, &pk, keys.clone()), ability.filter.clone()]);
                let mut update = Query::new_select(model, write).update();
                for (index, value) in &assignments {
                    update.assignments.set(stmt::Projection::single(*index), value.clone());
                }

                s.exec(Statement::Update(update)).await?;

                // the rows as updated must still be rows the caller may change
                let after = filter::and(vec![key_filter(model, &pk, keys.clone()), ability.filter.clone()]);
                if s.select(model, after, &[], None, None).await?.len() != keys.len() {
                    if !atomic {
                        // no transaction to roll back: put the old values back
                        for row in &targets {
                            let mut undo =
                                Query::new_select(model, key_filter(model, &pk, vec![row.key(&pk)])).update();

                            for (index, _) in &assignments {
                                undo.assignments
                                    .set(stmt::Projection::single(*index), Expr::Value(row.values[*index].clone()));
                            }

                            s.exec(Statement::Update(undo)).await?;
                        }
                    }

                    return Err(Error::forbidden(format!("Not allowed to {action} this `{}` like that", m.name)));
                }

                s.changed(model, crate::pubsub::ChangeKind::Update, &keys);
                s.read_by_keys(model, keys, None).await
            })
        })
        .await
    }

    /// Reads rows the caller may `action`, as JSON, for host resolvers.
    pub async fn find(&self, model: ModelId, args: ListArgs, action: &str) -> Result<Vec<serde_json::Value>, Error> {
        let rows = self.find_rows(model, args, action).await?;
        Ok(rows.iter().map(|r| r.to_json(self.meta())).collect())
    }

    /// [`find`](Self::find), returning the rows with their column masks.
    pub async fn find_rows(&self, model: ModelId, args: ListArgs, action: &str) -> Result<Vec<Row>, Error> {
        let ability = self.ability(model, action).await?;
        let filter = filter::and(vec![args.filter.clone().unwrap_or_else(filter::always), ability.filter.clone()]);
        let limit = resolve_limit(ability.limit, args.limit, None);
        let rows = self.select(model, filter, &args.order, limit, args.offset).await?;
        let mut rows = self.app_filter(model, action, rows).await?;
        self.mask(model, &ability, &mut rows).await?;
        Ok(rows)
    }
}

/// Reads a GraphQL input value for a column.
pub fn column_value(meta: &Meta, model: ModelId, column: &str, value: &Gql) -> Result<Value, Error> {
    let m = meta.model(model);
    let c = m.column(column).ok_or_else(|| Error::new(format!("unknown column `{column}` on `{}`", m.name)))?;
    from_gql(&c.ty, value)
}
