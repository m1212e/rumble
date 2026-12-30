//! A temporary bridge for what Toasty can't write yet: tables in a schema and
//! lists with null in them. The [`Bridge`] driver changes the statements of
//! Toasty right before they run, and reports all statements.

mod null_items;
mod table_name;

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse, Operation};
use toasty_core::schema::Schema;
use toasty_core::schema::db::AppliedMigration;
use toasty_core::stmt;

pub(crate) use self::null_items::marked;
pub use self::table_name::{escaped, quoted, split_table_name, table_name, unescaped};
use crate::engine::telemetry;

/// Wraps a driver to change what this module bridges.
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

/// The SQL Toasty writes for a statement.
pub(crate) fn sql_of(schema: &Schema, statement: stmt::Statement) -> String {
    toasty_sql::Serializer::postgresql(&schema.db).serialize(&toasty_sql::Statement::from(statement))
}

/// The operation with the nulls in its lists.
fn bridged(mut op: Operation) -> Operation {
    match &mut op {
        Operation::Insert(insert) => null_items::unmark(&mut insert.params),
        Operation::QuerySql(query) => null_items::unmark(&mut query.params),
        _ => {}
    }

    op
}

#[derive(Debug)]
struct BridgeConnection(Box<dyn Connection>);

#[async_trait]
impl Connection for BridgeConnection {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> toasty_core::Result<ExecResponse> {
        if let Operation::RawSql(raw) = &op
            && crate::engine::callers::marked_caller(&raw.sql).is_some()
        {
            return self.0.exec(schema, op).await;
        }

        let op = bridged(op);
        let span = telemetry::query_span(schema, &op);
        let result = tracing::Instrument::instrument(self.0.exec(schema, op), span.clone()).await;
        if let Err(e) = &result {
            crate::engine::telemetry::fail(&span, &e.to_string());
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
