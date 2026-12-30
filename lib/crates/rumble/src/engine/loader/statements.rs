//! Statements without any checks: reads of the planner, and Toasty's writes.

use toasty_core::driver::Rows;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Statement, Value};

use super::{ListArgs, Row};
use crate::engine::Error;
use crate::engine::filter;
use crate::engine::plan::Select;
use crate::engine::session::Session;

impl Session {
    /// How many rows match `filter`, without any checks.
    pub(super) async fn count_matching(&self, model: ModelId, filter: Expr) -> Result<u64, Error> {
        self.count_flat(model, &filter).await.map_err(|e| e.in_sql("the condition"))
    }

    /// Every row matching `filter`, without any checks.
    pub(super) async fn select_all(&self, model: ModelId, filter: Expr) -> Result<Vec<Row>, Error> {
        let args = ListArgs { filter: Some(filter), ..Default::default() };
        self.select(model, Select { args, ..Default::default() }).await
    }

    /// Runs a select, without any checks.
    pub(super) async fn select(&self, model: ModelId, select: Select) -> Result<Vec<Row>, Error> {
        let args = &select.args;
        if args.filter.as_ref().is_some_and(filter::is_never) || args.limit.is_some_and(|limit| limit <= 0) {
            return Ok(vec![]);
        }

        self.select_flat(model, &select).await.map_err(|e| e.in_sql("the read"))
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
