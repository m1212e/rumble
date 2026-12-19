//! Transactions shared with the host: the engine's reads and writes, the
//! host's own queries (Drizzle in TS, Toasty in Rust) on one connection.
//!
//! A transaction session runs its statements through its own Toasty `Db`
//! over that one connection. Toasty's own transactions inside it (e.g. a
//! cascading delete) become savepoints. Writes are announced to live
//! queries once the transaction commits.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use toasty_core::driver::operation::Transaction as TxOp;
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse, Operation};
use toasty_core::schema::db::{AppliedMigration, Migration};
use toasty_core::schema::Schema;

use crate::pubsub::Change;
use crate::{Error, Session};

/// The state a transaction session shares.
pub(crate) struct TxState {
    pub db: toasty::Db,
    /// Changes to announce once the transaction commits.
    pub pending: Mutex<Vec<Change>>,
}

/// A transaction: read and write through [`Transaction::session`] (the
/// caller's abilities) and [`Transaction::db`] (your own Toasty queries).
/// Dropping it without [`Transaction::commit`] rolls back.
pub struct Transaction {
    session: Arc<Session>,
    state: Arc<TxState>,
    /// The connection, when rumble opened the transaction (not the host).
    owned: Option<Shared>,
    done: bool,
}

/// The transaction's connection; taken out when it ends, so handles that
/// outlive the transaction fail instead of running outside it.
type Shared = Arc<tokio::sync::Mutex<Option<Box<dyn Connection>>>>;

fn over() -> toasty_core::Error {
    toasty_core::Error::invalid_statement("the transaction is over")
}

/// Connections kept for the next transaction, so each one does not open a
/// connection of its own.
#[derive(Default)]
pub(crate) struct Idle(Mutex<Vec<Box<dyn Connection>>>);

/// How many idle transaction connections stay open.
const IDLE: usize = 8;

impl Idle {
    fn take(&self) -> Option<Box<dyn Connection>> {
        let mut idle = self.0.lock().unwrap();
        while let Some(conn) = idle.pop() {
            if conn.is_valid() {
                return Some(conn);
            }
        }
        None
    }

    /// Keeps a connection whose transaction ended.
    fn give_back(&self, conn: Box<dyn Connection>) {
        let mut idle = self.0.lock().unwrap();
        if conn.is_valid() && idle.len() < IDLE {
            idle.push(conn);
        }
    }
}

impl Session {
    /// Opens a transaction on a new connection.
    pub async fn begin(&self) -> Result<Transaction, Error> {
        let mut conn = match self.inner.tx_connections.take() {
            Some(conn) => conn,
            None => self.inner.db.driver().connect(&ConnectContext::default()).await?,
        };
        conn.exec(self.inner.db.schema(), TxOp::start().into()).await?;
        let shared: Shared = Arc::new(tokio::sync::Mutex::new(Some(conn)));
        let mut tx = self.transaction_on(shared.clone()).await?;
        tx.owned = Some(shared);
        Ok(tx)
    }

    /// Joins a transaction the host opened on a connection of `driver`
    /// (e.g. a Drizzle transaction's client). The host commits or rolls
    /// back; call [`Transaction::commit`] after it committed, so live
    /// queries hear of the writes.
    pub async fn join(&self, driver: impl Driver) -> Result<Transaction, Error> {
        let conn = crate::sql_bridge::Bridge(driver).connect(&ConnectContext::default()).await?;
        self.transaction_on(Arc::new(tokio::sync::Mutex::new(Some(conn)))).await
    }

    async fn transaction_on(&self, conn: Shared) -> Result<Transaction, Error> {
        let mut models = toasty_core::schema::app::ModelSet::new();
        for model in self.inner.db.schema().app.models.values() {
            models.add(model.clone());
        }
        let mut builder = toasty::Db::builder();
        builder
            .models(models)
            .pool_health_check_interval(None)
            .pool_wait_timeout(None)
            .pool_create_timeout(None)
            .max_pool_size(1);
        let db = builder.build(Pinned { conn, capability: self.inner.db.driver().capability() }).await?;
        let state = Arc::new(TxState { db, pending: Mutex::new(vec![]) });
        let session = Arc::new(self.in_transaction(state.clone()));
        Ok(Transaction { session, state, owned: None, done: false })
    }
}

impl Transaction {
    /// The caller's session inside the transaction.
    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// A Toasty handle inside the transaction, for your own queries.
    pub fn db(&self) -> toasty::Db {
        self.state.db.clone()
    }

    /// Commits (when rumble opened the transaction), then announces the
    /// writes to live queries.
    pub async fn commit(mut self) -> Result<(), Error> {
        self.done = true;
        if let Some(conn) = self.owned.take() {
            self.end(conn, TxOp::Commit).await?;
        }
        let pending = std::mem::take(&mut *self.state.pending.lock().unwrap());
        for change in pending {
            self.session.inner.pubsub.publish(change);
        }
        Ok(())
    }

    /// Rolls back (when rumble opened the transaction) and forgets the writes.
    pub async fn rollback(mut self) -> Result<(), Error> {
        self.done = true;
        if let Some(conn) = self.owned.take() {
            self.end(conn, TxOp::Rollback).await?;
        }
        Ok(())
    }

    async fn end(&self, conn: Shared, op: TxOp) -> Result<(), Error> {
        let schema = self.state.db.schema().clone();
        let inner = self.session.inner.clone();
        finish(conn, schema, op, inner).await
    }
}

/// Ends an owned transaction and keeps its connection for the next one.
async fn finish(conn: Shared, schema: Arc<Schema>, op: TxOp, inner: Arc<crate::session::Inner>) -> Result<(), Error> {
    let Some(mut conn) = conn.lock().await.take() else { return Ok(()) };
    conn.exec(&schema, op.into()).await?;
    inner.tx_connections.give_back(conn);
    Ok(())
}

impl Drop for Transaction {
    fn drop(&mut self) {
        let Some(conn) = self.owned.take().filter(|_| !self.done) else { return };
        tracing::debug!("transaction dropped without commit: rolling back");
        let schema = self.state.db.schema().clone();
        let inner = self.session.inner.clone();
        let rollback = async move {
            let _ = finish(conn, schema, TxOp::Rollback, inner).await;
        };
        // without a runtime the connection closes, which rolls back too
        #[cfg(not(target_arch = "wasm32"))]
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(rollback);
        }
        #[cfg(target_arch = "wasm32")]
        drop(rollback);
    }
}

/// A driver over one connection already in a transaction.
#[derive(Debug)]
struct Pinned {
    conn: Shared,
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
        Ok(Box::new(PinnedConnection(self.conn.clone())))
    }

    fn max_connections(&self) -> Option<usize> {
        Some(1)
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        Err(toasty_core::Error::unsupported_feature("reset_db inside a transaction"))
    }
}

#[derive(Debug)]
struct PinnedConnection(Shared);

/// Toasty's transactions inside ours are savepoints.
const SAVEPOINT: &str = "rumble";

#[async_trait]
impl Connection for PinnedConnection {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> toasty_core::Result<ExecResponse> {
        let mut guard = self.0.lock().await;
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
