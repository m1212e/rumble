//! Spike of the shared rumble engine.
//!
//! One crate, compiled natively for the Rust API and to wasm for the
//! TypeScript package. All query building and execution goes through Toasty;
//! the host only supplies a Toasty `Driver` and evaluates its own ability
//! conditions.

pub mod catalog;
pub mod filter;
mod json;

use std::collections::HashMap;
use std::fmt;

use toasty::Executor;
use toasty_core::driver::{Driver, Rows};
use toasty_core::schema::app::{FieldTy, ModelId, Schema};
use toasty_core::stmt::{self, Expr, Include, Limit, LimitOffset, Path, Query, Statement, Value};

pub use catalog::{Catalog, Names};

#[derive(Debug, Clone)]
pub struct Error(String);

impl Error {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<toasty_core::Error> for Error {
    fn from(e: toasty_core::Error) -> Self {
        Self(e.to_string())
    }
}

/// A rule that grants an action on a model.
#[derive(Debug, Clone)]
pub enum Condition {
    /// Allowed on every row.
    Always,
    /// Allowed on the rows matching the filter.
    When(Expr),
}

/// Ability rules, keyed by model and action. Conditions that depend on the
/// request are evaluated by the host and passed per request.
#[derive(Debug, Default, Clone)]
pub struct Abilities {
    rules: HashMap<(ModelId, String), Vec<Condition>>,
}

impl Abilities {
    pub fn allow(&mut self, model: ModelId, action: &str, condition: Condition) {
        self.rules
            .entry((model, action.to_string()))
            .or_default()
            .push(condition);
    }

    /// The filter a request may see: the OR of every granted condition, or
    /// `false` when nothing was granted.
    pub fn filter(&self, model: ModelId, action: &str, dynamic: &[Condition]) -> Expr {
        let mut operands = Vec::new();
        let rules = self.rules.get(&(model, action.to_string()));
        for condition in rules.into_iter().flatten().chain(dynamic) {
            match condition {
                Condition::Always => return Expr::Value(Value::Bool(true)),
                Condition::When(expr) => operands.push(expr.clone()),
            }
        }
        filter::or(operands)
    }
}

/// A relation to load alongside the rows, with the filter its rows must pass.
#[derive(Debug, Clone)]
pub struct IncludeSpec {
    pub field: String,
    pub filter: Option<Expr>,
}

#[derive(Debug, Clone, Default)]
pub struct FindMany {
    pub filter: Option<Expr>,
    pub include: Vec<IncludeSpec>,
    pub limit: Option<i64>,
}

pub struct Engine {
    db: toasty::Db,
    names: Names,
    schema: std::sync::Arc<toasty_core::schema::Schema>,
}

impl Engine {
    /// Builds the Toasty schema from a catalog and connects through `driver`.
    pub async fn from_catalog(catalog: &Catalog, driver: impl Driver) -> Result<Self, Error> {
        let (models, names) = catalog.build()?;
        let mut builder = toasty::Db::builder();
        builder
            .models(models)
            .pool_health_check_interval(None)
            .pool_wait_timeout(None)
            .pool_create_timeout(None)
            .max_pool_size(1);
        let db = builder.build(driver).await?;
        let schema = db.schema().clone();
        Ok(Self { db, names, schema })
    }

    pub fn names(&self) -> &Names {
        &self.names
    }

    pub fn schema(&self) -> &Schema {
        &self.schema.app
    }

    pub fn path(&self, model: &str, segments: &[&str]) -> Result<(Path, ModelId), Error> {
        filter::path(&self.schema.app, &self.names, model, segments)
    }

    /// Runs a read and returns the rows as JSON.
    pub async fn find_many(
        &self,
        model: &str,
        query: FindMany,
    ) -> Result<serde_json::Value, Error> {
        let model_id = self.names.model(model)?;
        let filter = query.filter.unwrap_or(Expr::Value(Value::Bool(true)));
        let mut select = Query::new_select(model_id, filter);
        select.single = false;

        let mut included = Vec::new();
        for spec in &query.include {
            let index = self.names.field(model_id, &spec.field)?;
            let target = match &self.schema.app.model(model_id).fields()[index].ty {
                FieldTy::BelongsTo(bt) => bt.target,
                FieldTy::Has(has) => has.target,
                _ => return Err(Error::new(format!("`{}` is not a relation", spec.field))),
            };
            let mut include = Include::new(Path::field(model_id, index));
            if let Some(f) = &spec.filter {
                let mut q = Query::new_select(target, f.clone());
                q.single = false;
                include.query = Some(q);
            }
            select.include(include);
            included.push(index);
        }

        if let Some(limit) = query.limit {
            select.limit = Some(Limit::Offset(LimitOffset {
                limit: Expr::Value(Value::I64(limit)),
                offset: None,
            }));
        }

        let mut db = self.db.clone();
        let response = db.exec_untyped(Statement::Query(select)).await?;
        let rows = match response.values {
            Rows::Stream(stream) => stream.collect().await?,
            Rows::Value(Value::List(values)) => values,
            Rows::Value(v) => vec![v],
            Rows::Count(_) => vec![],
        };

        let out = rows
            .into_iter()
            .map(|row| json::row(&self.schema.app, model_id, row, &included))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(serde_json::Value::Array(out))
    }

    /// Runs SQL through Toasty's raw SQL path (setup, seeding).
    pub async fn raw(&self, sql: &str) -> Result<u64, Error> {
        let mut db = self.db.clone();
        let n = toasty::sql::statement(sql).exec(&mut db).await?;
        Ok(n)
    }
}

pub use stmt::Value as ToastyValue;
