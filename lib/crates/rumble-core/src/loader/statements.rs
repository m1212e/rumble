//! Statements without any checks: the planner's where it can, else Toasty's.

use std::collections::HashMap;

use toasty_core::driver::Rows;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{
    self, Expr, Limit, LimitOffset, OrderBy, OrderByExpr, Path, Query, Returning, Statement, Value,
};

use super::{ListArgs, Row, hkey, key_chunks, key_filter};
use crate::Error;
use crate::filter;
use crate::plan::{PlanError, Select};
use crate::session::Session;

impl Session {
    /// How many rows match `filter`, without any checks.
    pub(super) async fn count_matching(&self, model: ModelId, filter: Expr) -> Result<u64, Error> {
        match self.count_flat(model, &filter).await {
            Err(PlanError::Unsupported(why)) => {
                tracing::debug!(why, "Toasty counts what the planner can't");
                self.count_by_toasty(model, filter).await
            }
            Err(PlanError::Failed(e)) => Err(e),
            Ok(count) => Ok(count),
        }
    }

    async fn count_by_toasty(&self, model: ModelId, filter: Expr) -> Result<u64, Error> {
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

    /// Every row matching `filter`, without any checks.
    pub(super) async fn select_all(&self, model: ModelId, filter: Expr) -> Result<Vec<Row>, Error> {
        let args = ListArgs { filter: Some(filter), ..Default::default() };
        self.select(model, Select { args, ..Default::default() }).await
    }

    /// Runs a select, without any checks. Toasty does what the planner can't,
    /// but knows neither masks nor locks.
    pub(super) async fn select(&self, model: ModelId, select: Select) -> Result<Vec<Row>, Error> {
        let args = &select.args;
        if args.filter.as_ref().is_some_and(filter::is_never) || args.limit.is_some_and(|limit| limit <= 0) {
            return Ok(vec![]);
        }

        match self.select_flat(model, &select).await {
            Ok(mut selected) => {
                self.fill(model, &mut selected.rows, &selected.missing).await?;
                Ok(selected.rows)
            }
            Err(PlanError::Unsupported(why)) => {
                tracing::debug!(why, "Toasty reads what the planner can't");
                if select.lock {
                    self.lock_by_key(model, select.args).await
                } else {
                    self.select_by_toasty(model, select.args).await
                }
            }
            Err(PlanError::Failed(e)) => Err(e),
        }
    }

    /// Reads rows with a condition only Toasty takes, and locks them: found
    /// once, locked by their keys, and asked again.
    async fn lock_by_key(&self, model: ModelId, args: ListArgs) -> Result<Vec<Row>, Error> {
        let pk = &self.meta().model(model).primary_key;
        let found = self.select_by_toasty(model, args.clone()).await?;
        let these = key_filter(model, pk, found.iter().map(|row| row.key(pk)).collect());

        let filter = Some(these.clone());
        let lock = Select { args: ListArgs { filter, ..Default::default() }, lock: true, ..Default::default() };
        match self.select_flat(model, &lock).await {
            // a key only Toasty can compare
            Err(PlanError::Unsupported(_)) => return Ok(found),
            Err(PlanError::Failed(e)) => return Err(e),
            Ok(_) => {}
        }

        let filter = Some(filter::and(args.filter.into_iter().chain([these]).collect()));
        self.select_by_toasty(model, ListArgs { filter, offset: None, ..args }).await
    }

    /// Reads the columns `missing` from `rows`, by their keys.
    async fn fill(&self, model: ModelId, rows: &mut [Row], missing: &[usize]) -> Result<(), Error> {
        if missing.is_empty() || rows.is_empty() {
            return Ok(());
        }

        let m = self.meta().model(model);
        let pk = &m.primary_key;
        let columns: Vec<Expr> = pk.iter().chain(missing).map(|f| Path::field(model, *f).into_stmt()).collect();
        let mut found: HashMap<String, Vec<Value>> = HashMap::new();
        for keys in key_chunks(rows.iter().map(|row| row.key(pk)).collect()) {
            let mut query = Query::new_select(model, key_filter(model, pk, keys));
            query.single = false;
            query.body.as_select_mut_unwrap().returning = Returning::Project(Expr::record_from_vec(columns.clone()));

            for record in self.exec(Statement::Query(query)).await? {
                let Value::Record(record) = record else {
                    return Err(Error::new(format!("expected a record, got {record:?}")));
                };

                let mut key: Vec<Value> = record.fields.into_iter().collect();
                let values = key.split_off(pk.len());
                found.insert(hkey(&key), values);
            }
        }

        for row in rows {
            // gone since: null, as for a row that never had a value
            let Some(values) = found.get(&row.hkey(pk)) else { continue };
            for (index, value) in missing.iter().zip(values) {
                row.values[*index] = value.clone();
            }
        }

        Ok(())
    }

    async fn select_by_toasty(&self, model: ModelId, args: ListArgs) -> Result<Vec<Row>, Error> {
        let ListArgs { filter, order, limit, offset } = args;
        let filter = filter.unwrap_or_else(filter::always);
        if filter::follows_junction(self.meta(), model, &filter) {
            return Err(Error::internal("a relation through another table next to a condition only Toasty takes"));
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
                offset: offset.map(|o| Expr::Value(Value::I64(o.max(0)))),
            }));
        }

        let m = self.meta().model(model);
        self.exec(Statement::Query(query)).await?.into_iter().map(|record| Row::from_record(m, record)).collect()
    }

    pub(super) async fn exec(&self, mut statement: Statement) -> Result<Vec<Value>, Error> {
        filter::fit_for_toasty(self.meta(), self.shared.db.schema(), &mut statement);

        let mut db = self.db().await?;
        let response = db.exec_untyped(statement).await?;

        Ok(match response.values {
            Rows::Stream(stream) => stream.collect().await?,
            Rows::Value(Value::List(values)) => values,
            Rows::Value(v) => vec![v],
            Rows::Count(n) => vec![Value::U64(n)],
        })
    }
}
