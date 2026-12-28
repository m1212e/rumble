//! A temporary bridge for SQL that Toasty cannot express yet: pg_trgm search
//! and tables in a schema. The [`Bridge`] driver rewrites the SQL Toasty
//! planned, right before it runs.

mod null_items;
mod table_name;
mod trigram;

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use toasty_core::driver::operation::{RawSql, RawSqlRet};
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse, Operation};
use toasty_core::schema::Schema;
use toasty_core::schema::db::AppliedMigration;
use toasty_core::stmt::{Type, Value};

use crate::Error;

pub(crate) use self::null_items::marked;
pub use self::table_name::{escaped, split_table_name, table_name, unescaped};
use self::trigram::has_marker;
pub(crate) use self::trigram::{distance_term, match_term};
pub use self::trigram::{rewrite, trigram_distance, trigram_match};

/// Wraps a driver to rewrite what this module bridges.
#[derive(Debug)]
pub struct Bridge<D>(pub D);

#[async_trait]
impl<D: Driver> Driver for Bridge<D> {
    fn url(&self) -> Cow<'_, str> {
        self.0.url()
    }

    fn capability(&self) -> &'static Capability {
        self.0.capability()
    }

    async fn connect(&self, cx: &ConnectContext) -> toasty_core::Result<Box<dyn Connection>> {
        Ok(Box::new(BridgeConnection(self.0.connect(cx).await?)))
    }

    fn max_connections(&self) -> Option<usize> {
        self.0.max_connections()
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        self.0.reset_db().await
    }
}

/// The `db.query` span of one statement (OpenTelemetry's database client
/// conventions), named after its operation, e.g. `SELECT`.
fn query_span(schema: &Schema, op: &Operation) -> tracing::Span {
    use tracing::field::Empty;

    let span = crate::telemetry::span!(
        "db.query",
        otel.name = Empty,
        otel.kind = "client",
        db.system.name = "postgresql",
        db.operation.name = Empty,
        db.query.text = Empty,
    );

    if span.is_disabled() {
        return span;
    }

    let text = match op {
        Operation::QuerySql(q) => {
            let statement = toasty_sql::Statement::from(q.stmt.clone());
            toasty_sql::Serializer::postgresql(&schema.db).serialize(&statement)
        }
        Operation::RawSql(q) => q.sql.clone(),
        op => {
            span.record("otel.name", op.name());
            span.record("db.operation.name", op.name());
            return span;
        }
    };

    let operation = text.split_whitespace().next().unwrap_or("").to_uppercase();
    span.record("otel.name", operation.as_str());
    span.record("db.operation.name", operation.as_str());
    span.record("db.query.text", text.as_str());
    span
}

/// The operation with what Toasty can't express written as SQL.
fn bridged(schema: &Schema, mut op: Operation) -> Operation {
    match &mut op {
        Operation::Insert(insert) => null_items::unmark(&mut insert.params),
        Operation::QuerySql(query) => null_items::unmark(&mut query.params),
        _ => {}
    }

    match op {
        Operation::QuerySql(q) if has_marker(&q.params) => {
            let statement = toasty_sql::Statement::from(q.stmt);
            let text = toasty_sql::Serializer::postgresql(&schema.db).serialize(&statement);
            let mut params = q.params;
            let sql = rewrite(&text, &mut params);
            let ret = q.ret.map_or(RawSqlRet::None, RawSqlRet::Types);
            Operation::RawSql(RawSql { sql, params, ret })
        }
        op => op,
    }
}

#[derive(Debug)]
struct BridgeConnection(Box<dyn Connection>);

#[async_trait]
impl Connection for BridgeConnection {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> toasty_core::Result<ExecResponse> {
        if let Operation::RawSql(raw) = &op
            && crate::callers::marked_caller(&raw.sql).is_some()
        {
            return self.0.exec(schema, op).await;
        }

        let op = bridged(schema, op);
        let span = query_span(schema, &op);
        let result = tracing::Instrument::instrument(self.0.exec(schema, op), span.clone()).await;
        if let Err(e) = &result {
            crate::telemetry::fail(&span, &e.to_string());
        }

        result
    }

    fn is_valid(&self) -> bool {
        self.0.is_valid()
    }

    async fn ping(&mut self) -> toasty_core::Result<()> {
        self.0.ping().await
    }

    async fn push_schema(&mut self, schema: &Schema) -> toasty_core::Result<()> {
        self.0.push_schema(schema).await
    }

    async fn applied_migrations(&mut self) -> toasty_core::Result<Vec<AppliedMigration>> {
        self.0.applied_migrations().await
    }

    async fn apply_migration(
        &mut self,
        id: u64,
        name: &str,
        migration: &toasty_core::schema::db::Migration,
    ) -> toasty_core::Result<()> {
        self.0.apply_migration(id, name, migration).await
    }
}

/// The one text that `sql` answers for the text `$1`.
pub(crate) async fn text(db: &mut dyn toasty::Executor, sql: &str, param: &str) -> Result<String, Error> {
    let query = toasty::sql::query(sql.to_owned())
        .column_types([Type::String])
        .bind_typed(Value::String(param.to_owned()), toasty_core::schema::db::Type::Text);

    let rows = query.exec(db).await?;
    match rows.into_iter().next() {
        Some(Value::Record(r)) => match r.fields.into_iter().next() {
            Some(Value::String(s)) => Ok(s),
            other => Err(Error::new(format!("unexpected result {other:?}"))),
        },
        other => Err(Error::new(format!("unexpected result {other:?}"))),
    }
}
