//! Postgres whose answers to the planner's statements can't be read, so that
//! the engine reads their rows level by level. Reads of a level must not merge
//! (`host_reads`), as one statement for many looks like the planner's.

use std::borrow::Cow;
use std::sync::Arc;

use toasty_core::Schema;
use toasty_core::driver::operation::Operation;
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse};
use toasty_core::schema::db::{AppliedMigration, Migration};
use toasty_core::stmt::{Value, ValueStream};
use toasty_driver_postgresql::PostgreSQL;

#[derive(Debug)]
pub struct ByLevels(pub PostgreSQL);

#[async_trait::async_trait]
impl Driver for ByLevels {
    fn url(&self) -> Cow<'_, str> {
        self.0.url()
    }

    fn capability(&self) -> &'static Capability {
        self.0.capability()
    }

    async fn connect(&self, cx: &ConnectContext) -> toasty_core::Result<Box<dyn Connection>> {
        Ok(Box::new(Unreadable(self.0.connect(cx).await?)))
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        self.0.reset_db().await
    }
}

#[derive(Debug)]
struct Unreadable(Box<dyn Connection>);

#[async_trait::async_trait]
impl Connection for Unreadable {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> toasty_core::Result<ExecResponse> {
        let planned = matches!(&op, Operation::RawSql(raw) if raw.sql.contains("coalesce(json_agg"));
        let response = self.0.exec(schema, op).await?;
        if !planned {
            return Ok(response);
        }

        let mut rows = response.values.into_value_stream().collect().await?;
        rows.fill(Value::record_from_vec(vec![Value::from("unreadable")]));
        Ok(ExecResponse::value_stream(ValueStream::from_vec(rows)))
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

    async fn apply_migration(&mut self, id: u64, name: &str, migration: &Migration) -> toasty_core::Result<()> {
        self.0.apply_migration(id, name, migration).await
    }
}
