//! Transactions shared with the host: the engine's reads and writes, the
//! host's own queries (Drizzle in TS, Toasty in Rust) on one connection.
//!
//! A transaction session runs its statements through its own Toasty `Db`
//! over that one connection. Toasty's own transactions inside it (e.g. a
//! cascading delete) become savepoints. Writes are announced to query
//! subscriptions once the transaction commits.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use toasty_core::driver::operation::Transaction as TxOp;
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse, Operation};
use toasty_core::schema::Schema;
use toasty_core::schema::db::{AppliedMigration, Migration};

use tokio::sync::oneshot;

use crate::pubsub::Change;
use crate::shared::Shared;
use crate::{Error, Session};

/// The state a transaction session shares.
pub(crate) struct TxState {
    pub db: toasty::Db,

    /// Changes to announce once the transaction commits.
    pub pending: Mutex<Vec<Change>>,

    /// The transaction's connection, for savepoints.
    conn: SharedConnection,

    /// One write at a time in a savepoint: rolling back to a savepoint
    /// would take back a concurrent write's statements, too.
    writes: Arc<tokio::sync::Mutex<()>>,

    /// A refused write could not be taken back: the transaction must not commit.
    broken: AtomicBool,
}

/// The savepoint a write inside a transaction runs in.
const WRITE_SAVEPOINT: &str = "rumble_write";

impl TxState {
    async fn op(&self, op: TxOp) -> Result<(), Error> {
        let mut guard = self.conn.lock().await;
        let conn = guard.as_mut().ok_or_else(over)?;
        conn.exec(self.db.schema(), op.into()).await?;
        Ok(())
    }

    async fn is_over(&self) -> bool {
        self.conn.lock().await.is_none()
    }

    /// Takes back what ran since the write's savepoint.
    async fn undo_write(&self) -> Result<(), Error> {
        // a cancelled write's last statement may still wait for the
        // connection: one more behind it, so it runs before the rollback
        let _ = toasty::sql::statement("SELECT 1").exec(&mut self.db.clone()).await;

        self.op(TxOp::RollbackToSavepoint(WRITE_SAVEPOINT.into())).await?;
        self.op(TxOp::ReleaseSavepoint(WRITE_SAVEPOINT.into())).await
    }
}

/// Where a write runs so that it happens entirely or not at all: a
/// transaction of its own, a savepoint of the caller's transaction, or
/// (drivers that can't hold a connection for a transaction) the pool,
/// where a refused write is undone by the write itself.
pub(crate) enum WriteScope<'s> {
    Own(Transaction),
    Savepoint(Box<Savepoint>),
    Pool(&'s Session),
}

/// A write inside the caller's transaction. Dropped without an end (a request
/// that was cancelled), it is taken back in the background; the transaction
/// waits for that before its next write and before it commits. A
/// transaction the host opened is the host's to commit, which can't wait.
pub(crate) struct Savepoint {
    /// The write's session: the caller's transaction, with changes of its own
    /// until the write is kept.
    session: Session,

    parent: Arc<TxState>,

    /// The write's turn, until it is kept or taken back.
    turn: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Savepoint {
    async fn keep(mut self) -> Result<(), Error> {
        // from here on the write counts, also if the caller stops waiting
        let _turn = self.turn.take();
        let own = self.session.tx.as_ref().expect("a transaction session");
        let changes = std::mem::take(&mut *own.pending.lock().unwrap());
        self.parent.pending.lock().unwrap().extend(changes);

        self.parent.op(TxOp::ReleaseSavepoint(WRITE_SAVEPOINT.into())).await
    }

    /// Starts taking the write back, once. In a task of its own: stopping
    /// between its statements would leave the savepoint in an unknown state.
    fn undo(&mut self) -> Option<oneshot::Receiver<Result<(), Error>>> {
        let turn = self.turn.take()?;
        let parent = self.parent.clone();
        let (done, result) = oneshot::channel();

        self.session.shared.runtime.spawn(async move {
            let undone = parent.undo_write().await;
            if let Err(e) = &undone
                && !parent.is_over().await
            {
                tracing::error!(error = %e, "taking back a write failed");
                parent.broken.store(true, Ordering::Release);
            }

            drop(turn);
            let _ = done.send(undone);
        });

        Some(result)
    }
}

impl Drop for Savepoint {
    fn drop(&mut self) {
        self.undo();
    }
}

impl WriteScope<'_> {
    pub fn session(&self) -> &Session {
        match self {
            WriteScope::Own(tx) => tx.session(),
            WriteScope::Savepoint(write) => &write.session,
            WriteScope::Pool(session) => session,
        }
    }

    /// Whether a failed write is taken back as a whole; otherwise the write
    /// has to undo what it did.
    pub fn atomic(&self) -> bool {
        !matches!(self, WriteScope::Pool(_))
    }

    /// Keeps the write (announced once the transaction commits).
    pub async fn commit(self) -> Result<(), Error> {
        match self {
            WriteScope::Own(tx) => tx.commit().await,
            WriteScope::Savepoint(write) => write.keep().await,
            WriteScope::Pool(_) => Ok(()),
        }
    }

    /// Takes the write back, and the changes it announced.
    pub async fn rollback(self) -> Result<(), Error> {
        match self {
            WriteScope::Own(tx) => tx.rollback().await,
            WriteScope::Savepoint(mut write) => {
                let undone = write.undo().expect("a write is taken back once");
                undone.await.map_err(|_| Error::new("the runtime stopped while taking back a write"))?
            }
            WriteScope::Pool(_) => Ok(()),
        }
    }
}

/// A transaction: read and write through [`Transaction::session`] (the
/// caller's abilities) and [`Transaction::db`] (your own Toasty queries).
/// Dropping it without [`Transaction::commit`] rolls back.
pub struct Transaction {
    session: Arc<Session>,
    state: Arc<TxState>,

    /// Counts against the transactions rumble may have open at once.
    _slot: Option<tokio::sync::OwnedSemaphorePermit>,

    /// The connection, when rumble opened the transaction (not the host).
    owned: Option<SharedConnection>,

    done: bool,
}

/// The transaction's connection; taken out when it ends, so handles that
/// outlive the transaction fail instead of running outside it.
type SharedConnection = Arc<tokio::sync::Mutex<Option<Box<dyn Connection>>>>;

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
        let slot = self.shared.tx_slots.clone().acquire_owned().await.map_err(|e| Error::new(e.to_string()))?;
        let mut conn = match self.shared.tx_connections.take() {
            Some(conn) => conn,
            None => self.shared.db.driver().connect(&ConnectContext::default()).await?,
        };

        conn.exec(self.shared.db.schema(), TxOp::start().into()).await?;

        let conn: SharedConnection = Arc::new(tokio::sync::Mutex::new(Some(conn)));
        let mut tx = self.transaction_on(conn.clone()).await?;
        tx.owned = Some(conn);
        tx._slot = Some(slot);
        Ok(tx)
    }

    /// Joins a transaction the host opened on a connection of `driver`
    /// (e.g. a Drizzle transaction's client). The host commits or rolls
    /// back; call [`Transaction::commit`] after it committed, so query
    /// subscriptions hear of the writes.
    pub async fn join(&self, driver: impl Driver) -> Result<Transaction, Error> {
        let conn = crate::sql_bridge::Bridge(driver).connect(&ConnectContext::default()).await?;
        self.transaction_on(Arc::new(tokio::sync::Mutex::new(Some(conn)))).await
    }

    async fn transaction_on(&self, conn: SharedConnection) -> Result<Transaction, Error> {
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

        let conn_handle = conn.clone();
        let db = builder.build(Pinned { conn, capability: self.shared.db.driver().capability() }).await?;
        let state = Arc::new(TxState {
            db,
            pending: Mutex::new(vec![]),
            conn: conn_handle,
            writes: Default::default(),
            broken: Default::default(),
        });

        let session = Arc::new(self.in_transaction(state.clone()));
        Ok(Transaction { session, state, _slot: None, owned: None, done: false })
    }
}

impl Session {
    /// A scope for one write: rolled back as a whole when a check after
    /// the write fails.
    pub(crate) async fn write_scope(&self) -> Result<WriteScope<'_>, Error> {
        match &self.tx {
            Some(tx) => {
                let turn = tx.writes.clone().lock_owned().await;
                tx.op(TxOp::Savepoint(WRITE_SAVEPOINT.into())).await?;

                // the same transaction, collecting the write's changes apart
                let own = Arc::new(TxState {
                    db: tx.db.clone(),
                    pending: Mutex::new(vec![]),
                    conn: tx.conn.clone(),
                    writes: Default::default(),
                    broken: Default::default(),
                });

                Ok(WriteScope::Savepoint(Box::new(Savepoint {
                    session: self.in_transaction(own),
                    parent: tx.clone(),
                    turn: Some(turn),
                })))
            }
            None if self.shared.atomic_writes => Ok(WriteScope::Own(self.begin().await?)),
            None => Ok(WriteScope::Pool(self)),
        }
    }

    /// Runs one write in a [`WriteScope`]: kept when it succeeds, rolled
    /// back when it fails.
    pub(crate) async fn atomically<T>(
        &self,
        write: impl for<'a> FnOnce(&'a Session, bool) -> futures_util::future::BoxFuture<'a, Result<T, Error>>,
    ) -> Result<T, Error> {
        let scope = self.write_scope().await?;
        let atomic = scope.atomic();
        match write(scope.session(), atomic).await {
            Ok(value) => {
                scope.commit().await?;
                Ok(value)
            }
            Err(e) => {
                if let Err(rollback) = scope.rollback().await {
                    tracing::error!(error = %rollback, "rolling back a refused write failed");
                }

                Err(e)
            }
        }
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
    /// writes to query subscriptions.
    pub async fn commit(mut self) -> Result<(), Error> {
        // a cancelled write is taken back first
        drop(self.state.writes.lock().await);

        if self.state.broken.load(Ordering::Acquire) {
            return Err(Error::new("a refused write could not be taken back: the transaction can't be committed"));
        }

        self.done = true;

        if let Some(conn) = self.owned.take() {
            self.end(conn, TxOp::Commit).await?;
        }

        let pending = std::mem::take(&mut *self.state.pending.lock().unwrap());
        for change in pending {
            self.session.shared.pubsub.publish(change);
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

    async fn end(&self, conn: SharedConnection, op: TxOp) -> Result<(), Error> {
        let schema = self.state.db.schema().clone();
        let shared = self.session.shared.clone();
        finish(conn, schema, op, shared).await
    }
}

/// Ends an owned transaction and keeps its connection for the next one.
async fn finish(conn: SharedConnection, schema: Arc<Schema>, op: TxOp, shared: Arc<Shared>) -> Result<(), Error> {
    let Some(mut conn) = conn.lock().await.take() else { return Ok(()) };
    conn.exec(&schema, op.into()).await?;
    shared.tx_connections.give_back(conn);
    Ok(())
}

impl Drop for Transaction {
    fn drop(&mut self) {
        let Some(conn) = self.owned.take().filter(|_| !self.done) else { return };
        tracing::debug!("transaction dropped without commit: rolling back");

        let schema = self.state.db.schema().clone();
        let shared = self.session.shared.clone();
        let rollback = async move {
            let _ = finish(conn, schema, TxOp::Rollback, shared).await;
        };

        self.session.shared.runtime.spawn(rollback);
    }
}

/// A driver over one connection already in a transaction.
#[derive(Debug)]
struct Pinned {
    conn: SharedConnection,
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
struct PinnedConnection(SharedConnection);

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
