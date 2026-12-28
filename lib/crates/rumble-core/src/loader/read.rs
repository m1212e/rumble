//! Reading rows level by level, one query per relation, for what the planner
//! can't read with one statement.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_graphql::SelectionField;
use toasty::Executor;
use toasty_core::driver::Rows;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{
    self, Direction, Expr, Limit, LimitOffset, OrderBy, OrderByExpr, Query, Returning, Statement, Value,
};

use super::{ListArgs, Related, Row, hkey, key_filter, resolve_limit};
use crate::Error;
use crate::abilities::{ColumnAccess, Resolved};
use crate::filter;
use crate::meta::RelationMeta;
use crate::plan::PlanError;
use crate::session::Session;
use crate::where_input;

/// The rows of a list that one statement returned.
pub(crate) struct Stretch {
    /// What the application filters kept.
    pub rows: Vec<Row>,

    /// How many rows there were before.
    pub found: usize,
}

/// Goes through a list whose application filters run after the statement: the
/// database can't tell how many rows they keep, so rows are read in stretches.
/// The first is as long as the page, which is enough when all rows are kept,
/// and later ones grow.
struct Stretches {
    offset: i64,
    size: i64,
}

impl Stretches {
    const SMALLEST_LATER: i64 = 100;
    const LARGEST: i64 = 5000;

    fn new(wanted: i64) -> Self {
        Self { offset: 0, size: wanted.min(Self::LARGEST) }
    }

    /// Moves on to the next stretch; `false` when this one was the last.
    fn advance(&mut self, found: usize) -> bool {
        let more = found as i64 >= self.size;
        self.offset += self.size;
        self.size = (self.size * 4).clamp(Self::SMALLEST_LATER, Self::LARGEST);
        more
    }
}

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
        let limit = resolve_limit(ability.limit, args.limit, self.shared.default_limit);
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

    /// Reads the page of `args`, whose limit and offset count only rows the
    /// application filters keep.
    async fn read_page(
        &self,
        model: ModelId,
        mut args: ListArgs,
        selection: Option<&SelectionField<'_>>,
        action: &str,
    ) -> Result<Vec<Row>, Error> {
        self.note_reads(crate::graphql::models_read(self.meta(), model, args.filter.as_ref(), selection));

        if !self.shared.abilities.has_app_filter(model, action) {
            return Ok(self.read_stretch(model, &args, selection, action).await?.rows);
        }

        let offset = args.offset.take().unwrap_or(0).max(0);
        let skip = usize::try_from(offset).unwrap_or(usize::MAX);
        let Some(limit) = args.limit else {
            let all = self.read_stretch(model, &args, selection, action).await?;
            return Ok(all.rows.into_iter().skip(skip).collect());
        };

        if limit <= 0 {
            return Ok(vec![]);
        }

        args.order.extend(self.key_order(model));
        let wanted = offset.saturating_add(limit);
        let mut stretches = Stretches::new(wanted);
        let mut rows = Vec::new();
        loop {
            (args.limit, args.offset) = (Some(stretches.size), Some(stretches.offset));
            let read = self.read_stretch(model, &args, selection, action).await?;
            rows.extend(read.rows);

            if rows.len() as i64 >= wanted || !stretches.advance(read.found) {
                break;
            }
        }

        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        Ok(rows.into_iter().skip(skip).take(limit).collect())
    }

    /// Reads rows with one statement if the planner can, else level by level.
    /// The limit and offset count the rows before the application filters.
    async fn read_stretch(
        &self,
        model: ModelId,
        args: &ListArgs,
        selection: Option<&SelectionField<'_>>,
        action: &str,
    ) -> Result<Stretch, Error> {
        let Some(selection) = selection else {
            return self.read_level(model, args, action).await;
        };

        let unsupported = match self.read_planned(model, args, selection, action).await {
            Ok(read) => return Ok(read),
            Err(PlanError::Failed(e)) => return Err(e),
            Err(PlanError::Unsupported(why)) => why,
        };

        // covers the level by level read
        let _fallback = crate::telemetry::span!("rumble.plan.fallback", rumble.plan.reason = %unsupported);
        let mut read = self.read_level(model, args, action).await?;
        Box::pin(self.attach(model, &mut read.rows, selection)).await?;
        Ok(read)
    }

    /// Orders by primary key, so that rows equal in the caller's order can't
    /// show up in two stretches of a list, or in none.
    fn key_order(&self, model: ModelId) -> impl Iterator<Item = (Expr, Direction)> {
        let m = self.meta().model(model);
        let key = m.primary_key.iter().filter_map(|field| m.column_by_index(*field));
        key.map(move |column| (column.path(model).into_stmt(), Direction::Asc))
    }

    /// Reads rows the caller may `action`, as JSON, for host resolvers.
    pub async fn find(&self, model: ModelId, args: ListArgs, action: &str) -> Result<Vec<serde_json::Value>, Error> {
        let rows = self.find_rows(model, args, action).await?;
        rows.iter().map(|r| r.to_json(self.meta())).collect()
    }

    /// [`find`](Self::find), returning the rows with their column masks.
    pub async fn find_rows(&self, model: ModelId, args: ListArgs, action: &str) -> Result<Vec<Row>, Error> {
        let ability = self.ability(model, action).await?;
        let limit = resolve_limit(ability.limit, args.limit, None);
        self.read_page(model, ListArgs { limit, ..args }, None, action).await
    }

    /// Rows of one model, filtered and masked, without their relations.
    async fn read_level(&self, model: ModelId, args: &ListArgs, action: &str) -> Result<Stretch, Error> {
        let ability = self.ability(model, action).await?;
        let filter = Some(ability.narrow(args.filter.clone()));
        let rows = self.select(model, ListArgs { filter, ..args.clone() }).await?;
        let found = rows.len();
        let mut rows = self.app_filter(model, action, rows).await?;
        self.mask(model, &ability, &mut rows).await?;
        Ok(Stretch { rows, found })
    }

    /// Reads rows by primary key, e.g. the rows a mutation returned.
    pub async fn read_by_keys(
        &self,
        model: ModelId,
        keys: Vec<Vec<Value>>,
        selection: Option<&SelectionField<'_>>,
    ) -> Result<Vec<Arc<Row>>, Error> {
        let pk = self.meta().model(model).primary_key.clone();
        let args = ListArgs {
            filter: Some(key_filter(model, &pk, keys.clone())),
            limit: Some(i64::MAX),
            ..Default::default()
        };

        let rows = self.read(model, args, selection).await?;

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

                c.from_json(self.meta(), v)
            })
            .collect()
    }

    /// Counts the rows matching `filter` that the caller may read.
    pub async fn count(&self, model: ModelId, filter: Option<Expr>, action: Option<&str>) -> Result<u64, Error> {
        let action = action.unwrap_or(&self.shared.read_action);
        self.note_reads(crate::graphql::models_read(self.meta(), model, filter.as_ref(), None));

        let filter = self.ability(model, action).await?.narrow(filter);
        if filter::is_never(&filter) {
            return Ok(0);
        }

        if self.shared.abilities.has_app_filter(model, action) {
            return self.count_kept(model, filter, action).await;
        }

        let mut query = Query::new_select(model, filter);
        let select = query.body.as_select_mut_unwrap();
        select.returning = Returning::Project(Expr::count_star());
        select.group_by = Some(stmt::GroupBy::implicit());
        query.single = true;

        let count = match self.exec(Statement::Query(query)).await?.into_iter().next() {
            Some(Value::Record(r)) => r.fields.into_iter().next(),
            other => other,
        };

        match count {
            Some(Value::U64(n)) => Ok(n),
            Some(Value::I64(n)) => Ok(n as u64),
            None => Ok(0),
            other => Err(Error::new(format!("unexpected count {other:?}"))),
        }
    }

    /// Counts the rows matching `filter` that the application filters keep,
    /// which takes reading them.
    async fn count_kept(&self, model: ModelId, filter: Expr, action: &str) -> Result<u64, Error> {
        let order = self.key_order(model).collect();
        let mut args = ListArgs { filter: Some(filter), order, ..Default::default() };
        let mut stretches = Stretches::new(Stretches::LARGEST);
        let mut count = 0;
        loop {
            (args.limit, args.offset) = (Some(stretches.size), Some(stretches.offset));
            let rows = self.select(model, args.clone()).await?;
            let found = rows.len();
            count += self.app_filter(model, action, rows).await?.len() as u64;

            if !stretches.advance(found) {
                return Ok(count);
            }
        }
    }

    /// Every row matching `filter`, without any checks.
    pub(super) async fn select_all(&self, model: ModelId, filter: Expr) -> Result<Vec<Row>, Error> {
        self.select(model, ListArgs { filter: Some(filter), ..Default::default() }).await
    }

    /// Runs a select, without any checks.
    async fn select(&self, model: ModelId, args: ListArgs) -> Result<Vec<Row>, Error> {
        let ListArgs { filter, order, limit, offset } = args;
        let filter = filter.unwrap_or_else(filter::always);
        if filter::is_never(&filter) || limit == Some(0) {
            return Ok(vec![]);
        }

        let mut query = Query::new_select(model, filter);
        query.single = false;

        if !order.is_empty() {
            let exprs = order.into_iter().map(|(expr, direction)| OrderByExpr { expr, order: Some(direction) });
            query.order_by = Some(OrderBy { exprs: exprs.collect() });
        }

        if limit.is_some() || offset.is_some() {
            query.limit = Some(Limit::Offset(LimitOffset {
                limit: Expr::Value(Value::I64(limit.unwrap_or(i64::MAX))),
                offset: offset.map(|o| Expr::Value(Value::I64(o))),
            }));
        }

        let m = self.meta().model(model);
        self.exec(Statement::Query(query)).await?.into_iter().map(|record| Row::from_record(m, record)).collect()
    }

    pub(super) async fn exec(&self, mut statement: Statement) -> Result<Vec<Value>, Error> {
        filter::fit_for_toasty(self.meta(), self.shared.db.schema(), &mut statement);

        let mut db = self.db();
        let response = db.exec_untyped(statement).await?;

        Ok(match response.values {
            Rows::Stream(stream) => stream.collect().await?,
            Rows::Value(Value::List(values)) => values,
            Rows::Value(v) => vec![v],
            Rows::Count(n) => vec![Value::U64(n)],
        })
    }

    /// Runs the application level filters of `model` and `action`. Each gets
    /// every row; a row stays if all of them keep it.
    async fn app_filter(&self, model: ModelId, action: &str, rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        let Some(keep) = self.app_filter_keep(model, action, &rows).await? else {
            return Ok(rows);
        };

        Ok(rows.into_iter().zip(keep).filter_map(|(r, k)| k.then_some(r)).collect())
    }

    /// Which rows all application level filters keep; `None` without filters.
    pub(crate) async fn app_filter_keep(
        &self,
        model: ModelId,
        action: &str,
        rows: &[Row],
    ) -> Result<Option<Vec<bool>>, Error> {
        let Some(filters) = self.shared.abilities.app_filters.get(&(model, action.to_string())) else {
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

        let input = crate::abilities::FilterRows { rows: rows.to_vec().into(), meta: self.shared.meta.clone() };
        let answers = tracing::Instrument::instrument(
            futures_util::future::join_all(filters.iter().map(|f| f(self.caller(), input.clone()))),
            span.clone(),
        )
        .await;

        let mut keep = vec![true; rows.len()];
        for answer in answers {
            let kept = answer.inspect_err(|e| crate::telemetry::fail(&span, e.message()))?;
            let kept: HashSet<usize> = kept.into_iter().collect();
            for (i, keep) in keep.iter_mut().enumerate() {
                *keep &= kept.contains(&i);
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
            let filter = filter::and(vec![key_filter(model, &pk, keys.clone()), group_filter.clone()]);
            for matched in self.select_all(model, filter).await? {
                for i in by_key.get(&matched.hkey(&pk)).into_iter().flatten() {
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

        let meta = self.shared.meta.clone();
        let m = meta.model(model);
        for child in selection.selection_set() {
            let Some(relation) = m.relation(child.name()) else {
                continue;
            };

            self.load_relation(relation, rows, &child).await?;
        }

        Ok(())
    }

    /// Loads the rows of `relation` that `child` asks for onto all of `rows`,
    /// under the name `child` has in the response.
    pub(crate) async fn load_relation(
        &self,
        relation: &RelationMeta,
        rows: &mut [Row],
        child: &SelectionField<'_>,
    ) -> Result<(), Error> {
        let arguments = child.arguments().map_err(|e| Error::new(e.message))?;
        let args = self.list_args(relation.target, &arguments, None).await?;
        let ability = self.ability(relation.target, &self.shared.read_action).await?;
        let mut children = self.related_rows(relation, rows, &args, &ability).await?;
        Box::pin(self.attach(relation.target, &mut children, child)).await?;

        let mut grouped: HashMap<String, Vec<Arc<Row>>> = HashMap::new();
        for c in children {
            grouped.entry(c.hkey(&relation.target_fields)).or_default().push(Arc::new(c));
        }

        let limit = resolve_limit(ability.limit, args.limit, self.shared.default_limit);
        let limit = limit.map_or(usize::MAX, |l| l.max(0) as usize);
        let offset = args.offset.unwrap_or(0).max(0) as usize;
        for row in rows.iter_mut() {
            let group = grouped.get(&row.hkey(&relation.source_fields)).filter(|_| shows_relation(row, relation));
            let mut group = group.into_iter().flatten().cloned();

            let related = if relation.many {
                Related::Many(group.skip(offset).take(limit).collect())
            } else {
                Related::One(group.next())
            };

            row.related.insert(response_name(child).to_string(), related);
        }

        Ok(())
    }

    /// The rows of `relation` for all of `rows`, not paged yet.
    async fn related_rows(
        &self,
        relation: &RelationMeta,
        rows: &[Row],
        args: &ListArgs,
        ability: &Resolved,
    ) -> Result<Vec<Row>, Error> {
        let mut seen = HashSet::new();
        let keys: Vec<Vec<Value>> = rows
            .iter()
            .filter(|r| shows_relation(r, relation))
            .map(|r| r.key(&relation.source_fields))
            .filter(|k| !k.iter().any(Value::is_null) && seen.insert(hkey(k)))
            .collect();

        let filter = filter::and(vec![
            key_filter(relation.target, &relation.target_fields, keys),
            args.filter.clone().unwrap_or_else(filter::always),
            ability.filter.clone(),
            where_input::visible_all(ability, &relation.target_fields),
            relation.rows(),
        ]);

        let all = ListArgs { filter: Some(filter), order: args.order.clone(), ..Default::default() };
        let children = self.select(relation.target, all).await?;
        let mut children = self.app_filter(relation.target, &self.shared.read_action, children).await?;
        self.mask(relation.target, ability, &mut children).await?;
        Ok(children)
    }
}

/// The name of a field in the response: its alias, if it has one.
pub(crate) fn response_name<'a>(field: &SelectionField<'a>) -> &'a str {
    field.alias().unwrap_or(field.name())
}

/// Rows hiding the columns a relation joins on must not reveal it.
fn shows_relation(row: &Row, relation: &RelationMeta) -> bool {
    !relation.source_fields.iter().any(|f| row.is_hidden(*f))
}
