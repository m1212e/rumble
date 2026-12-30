//! Toasty over the one connection of a transaction.

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use toasty_core::driver::operation::Transaction as TxOp;
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse, Operation};
use toasty_core::schema::Schema;
use toasty_core::schema::db::{AppliedMigration, Migration};

use super::SharedConnection;
use crate::engine::{Error, Session};

impl Session {
    /// Toasty over the one connection of a transaction.
    pub(super) async fn pinned(&self, conn: SharedConnection) -> Result<toasty::Db, Error> {
        let mut models = toasty_core::schema::app::ModelSet::new();
        for model in self.shared.db.schema().app.models.values() {
            models.add(model.clone());
        }

        let mut builder = toasty::Db::builder();
        builder
            .models(models)
            .pool_health_check_interval(None)
            .pool_wait_timeout(None)
            .pool_create_timeout(None)
            .max_pool_size(1);

        let capability = self.shared.db.driver().capability();
        Ok(builder.build(Pinned { conn: PinnedConnection { conn }, capability }).await?)
    }
}

pub(super) fn over() -> toasty_core::Error {
    toasty_core::Error::invalid_statement("the transaction is over")
}

/// A driver over one connection already in a transaction.
#[derive(Debug)]
struct Pinned {
    conn: PinnedConnection,
    capability: &'static Capability,
}

#[async_trait]
impl Driver for Pinned {
    fn url(&self) -> Cow<'_, str> {
        Cow::Borrowed("rumble-transaction")
    }

    fn capability(&self) -> &'static Capability {
        self.capability
    }

    async fn connect(&self, _cx: &ConnectContext) -> toasty_core::Result<Box<dyn Connection>> {
        Ok(Box::new(self.conn.clone()))
    }

    fn max_connections(&self) -> Option<usize> {
        Some(1)
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature("reset_db inside a transaction"))
    }
}

#[derive(Debug, Clone)]
struct PinnedConnection {
    conn: SharedConnection,
}

/// Toasty's transactions inside ours are savepoints.
const SAVEPOINT: &str = "rumble";

#[async_trait]
impl Connection for PinnedConnection {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> toasty_core::Result<ExecResponse> {
        let mut guard = self.conn.lock().await;
        let conn = guard.as_mut().ok_or_else(over)?;
        match op {
            Operation::Transaction(TxOp::Start { .. }) => {
                conn.exec(schema, TxOp::Savepoint(SAVEPOINT.into()).into()).await
            }
            Operation::Transaction(TxOp::Commit) => {
                conn.exec(schema, TxOp::ReleaseSavepoint(SAVEPOINT.into()).into()).await
            }
            Operation::Transaction(TxOp::Rollback) => {
                conn.exec(schema, TxOp::RollbackToSavepoint(SAVEPOINT.into()).into()).await?;
                conn.exec(schema, TxOp::ReleaseSavepoint(SAVEPOINT.into()).into()).await
            }
            op => conn.exec(schema, op).await,
        }
    }

    fn is_valid(&self) -> bool {
        true
    }

    async fn ping(&mut self) -> toasty_core::Result<()> {
        Ok(())
    }

    async fn push_schema(&mut self, _schema: &Schema) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature("push_schema inside a transaction"))
    }

    async fn applied_migrations(&mut self) -> toasty_core::Result<Vec<AppliedMigration>> {
        Ok(vec![])
    }

    async fn apply_migration(&mut self, _id: u64, _name: &str, _m: &Migration) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature("migrations inside a transaction"))
    }
}
