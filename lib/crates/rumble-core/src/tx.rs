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

use tokio::sync::{
    OwnedMutexGuard, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, oneshot,
};

use crate::pubsub::Change;
use crate::{Error, Session};

/// The state a transaction session shares.
pub(crate) struct TxState {
    /// Runs the session's statements.
    pub db: toasty::Db,

    /// Runs the statements of a write, whose turn it is.
    writing: toasty::Db,

    /// Changes to announce once the transaction commits.
    pub pending: Mutex<Vec<Change>>,

    /// The transaction's connection, for savepoints.
    conn: SharedConnection,

    /// One write at a time in a savepoint: rolling back to a savepoint
    /// would take back a concurrent write's statements, too.
    writes: Arc<tokio::sync::Mutex<()>>,

    /// Held by a write while it runs: everybody else's statements wait, so they
    /// neither see nor share what a refused write takes back.
    gate: Gate,

    /// For the session of a write: its hold on the gate.
    held: Mutex<Option<OwnedRwLockWriteGuard<()>>>,

    /// A refused write could not be taken back: the transaction must not commit.
    broken: AtomicBool,
}

type Gate = Arc<RwLock<()>>;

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

    /// Fails when a statement of the transaction failed before. Postgres
    /// answers its `COMMIT` with a rollback then, and no error.
    async fn probe(&self) -> Result<(), Error> {
        toasty::sql::statement("SELECT 1").exec(&mut self.writing.clone()).await?;
        Ok(())
    }

    /// Waits for a write that runs. None starts while the turn is held, or
    /// after the connection is gone.
    async fn turn(&self) -> OwnedMutexGuard<()> {
        self.writes.clone().lock_owned().await
    }

    fn unbroken(&self) -> Result<(), Error> {
        if self.broken.load(Ordering::Acquire) {
            return Err(Error::new("a refused write could not be taken back: the transaction can't be committed"));
        }

        Ok(())
    }

    /// Takes back what ran since the write's savepoint.
    async fn undo_write(&self) -> Result<(), Error> {
        // a cancelled write's last statement may still wait for the
        // connection: one more behind it, so it runs before the rollback
        let _ = self.probe().await;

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
    turn: Option<OwnedMutexGuard<()>>,
}

impl Savepoint {
    async fn keep(mut self) -> Result<(), Error> {
        // from here on the write counts, also if the caller stops waiting
        let _turn = self.turn.take();
        let own = self.session.tx.as_ref().expect("a transaction session");
        let _held = own.held.lock().unwrap().take();
        let changes = std::mem::take(&mut *own.pending.lock().unwrap());
        self.parent.pending.lock().unwrap().extend(changes);

        self.parent.op(TxOp::ReleaseSavepoint(WRITE_SAVEPOINT.into())).await
    }

    /// Starts taking the write back, once. In a task of its own: stopping
    /// between its statements would leave the savepoint in an unknown state.
    fn undo(&mut self) -> Option<oneshot::Receiver<Result<(), Error>>> {
        let turn = self.turn.take()?;
        let parent = self.parent.clone();
        let held = self.session.tx.as_ref().and_then(|own| own.held.lock().unwrap().take());
        let (done, result) = oneshot::channel();

        self.session.shared.runtime.spawn(async move {
            // a write that was cancelled while it asked a filter has let go
            let held = match held {
                Some(held) => held,
                None => parent.gate.clone().write_owned().await,
            };

            let undone = parent.undo_write().await;
            if let Err(e) = &undone
                && !parent.is_over().await
            {
                tracing::error!(error = %e, "taking back a write failed");
                parent.broken.store(true, Ordering::Release);
            }

            drop((held, turn));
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
    _slot: Option<Slot>,

    /// Rumble opened the transaction, not the host.
    owned: bool,

    /// The host has statements of its own in it.
    exposed: bool,

    done: bool,
}

/// No write starts in the transaction until it is dropped.
pub struct QuietTransaction(#[expect(dead_code, reason = "given back when dropped")] OwnedRwLockReadGuard<()>);

/// Counts as one open transaction until it is dropped.
pub struct Slot(#[expect(dead_code, reason = "given back when dropped")] OwnedSemaphorePermit);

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
        self.open(true).await
    }

    async fn open(&self, exposed: bool) -> Result<Transaction, Error> {
        let slot = self.slot().await?;
        let mut conn = match self.shared.tx_connections.take() {
            Some(conn) => conn,
            None => self.shared.db.driver().connect(&ConnectContext::default()).await?,
        };

        conn.exec(self.shared.db.schema(), TxOp::start().into()).await?;

        let mut tx = self.transaction_on(conn, exposed).await?;
        tx.owned = true;
        tx._slot = Some(slot);
        Ok(tx)
    }

    /// Room for one more transaction. Take it before opening a transaction of
    /// your own to [`join`](Self::join), and drop it after the end: rules and
    /// filters that ask the database need a connection meanwhile.
    pub async fn slot(&self) -> Result<Slot, Error> {
        let slot = self.shared.tx_slots.clone().acquire_owned().await;
        slot.map(Slot).map_err(|e| Error::new(e.to_string()))
    }

    /// Joins a transaction the host opened on a connection of `driver`
    /// (e.g. a Drizzle transaction's client). The host commits or rolls
    /// back: call [`Transaction::close`] before that, and
    /// [`Transaction::commit`] after it committed, so query subscriptions hear
    /// of the writes.
    pub async fn join(&self, driver: impl Driver) -> Result<Transaction, Error> {
        let conn = crate::sql_bridge::Bridge(driver).connect(&ConnectContext::default()).await?;
        self.transaction_on(conn, true).await
    }

    async fn transaction_on(&self, conn: Box<dyn Connection>, exposed: bool) -> Result<Transaction, Error> {
        let conn: SharedConnection = Arc::new(tokio::sync::Mutex::new(Some(conn)));
        let gate = Gate::default();
        let writing = self.pinned(conn.clone(), None).await?;

        // a transaction of a single write has nobody to keep out
        let db = if exposed { self.pinned(conn.clone(), Some(gate.clone())).await? } else { writing.clone() };
        let state = Arc::new(TxState {
            db,
            writing,
            pending: Mutex::new(vec![]),
            conn,
            writes: Default::default(),
            gate,
            held: Default::default(),
            broken: Default::default(),
        });

        let session = Arc::new(self.in_transaction(state.clone()));
        Ok(Transaction { session, state, _slot: None, owned: false, exposed, done: false })
    }

    /// Toasty over the one connection of a transaction.
    async fn pinned(&self, conn: SharedConnection, gate: Option<Gate>) -> Result<toasty::Db, Error> {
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
        Ok(builder.build(Pinned { conn: PinnedConnection { conn, gate }, capability }).await?)
    }

    /// Awaits host code during a write. The rest of the transaction goes on
    /// meanwhile, as the host code may wait for a statement there.
    pub(crate) async fn letting_others_in<T>(&self, host: impl Future<Output = T>) -> T {
        let Some(tx) = &self.tx else { return host.await };
        let held = tx.held.lock().unwrap().take();
        if held.is_none() {
            return host.await;
        }

        drop(held);
        let answer = host.await;
        let held = tx.gate.clone().write_owned().await;
        *tx.held.lock().unwrap() = Some(held);
        answer
    }
}

impl Session {
    /// A scope for one write: rolled back as a whole when a check after
    /// the write fails.
    pub(crate) async fn write_scope(&self) -> Result<WriteScope<'_>, Error> {
        match &self.tx {
            Some(tx) => {
                let turn = tx.turn().await;
                let held = tx.gate.clone().write_owned().await;
                tx.op(TxOp::Savepoint(WRITE_SAVEPOINT.into())).await?;

                // the same transaction, collecting the write's changes apart
                let own = Arc::new(TxState {
                    db: tx.writing.clone(),
                    writing: tx.writing.clone(),
                    pending: Mutex::new(vec![]),
                    conn: tx.conn.clone(),
                    writes: Default::default(),
                    gate: tx.gate.clone(),
                    held: Mutex::new(Some(held)),
                    broken: Default::default(),
                });

                Ok(WriteScope::Savepoint(Box::new(Savepoint {
                    session: self.in_transaction(own),
                    parent: tx.clone(),
                    turn: Some(turn),
                })))
            }
            None if self.shared.atomic_writes => Ok(WriteScope::Own(self.open(false).await?)),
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

    /// Waits until none of the transaction's writes runs, so that a statement
    /// of the host's own is not taken back with one that is refused.
    pub fn quiet(&self) -> impl Future<Output = QuietTransaction> + Send + use<> {
        let gate = self.state.gate.clone();
        async move { QuietTransaction(gate.read_owned().await) }
    }

    /// Ends the engine's part in a transaction of the host, before the host
    /// commits it (`keep`) or rolls it back: a write that runs is waited for,
    /// and from then on nothing runs. Fails when the transaction can't be
    /// committed.
    pub async fn close(&self, keep: bool) -> Result<(), Error> {
        let _turn = self.state.turn().await;
        if keep && !self.state.is_over().await {
            self.state.unbroken()?;
            self.state.probe().await?;
        }

        self.state.conn.lock().await.take();
        Ok(())
    }

    /// Commits (when rumble opened the transaction), then announces the
    /// writes to query subscriptions.
    pub async fn commit(mut self) -> Result<(), Error> {
        // a cancelled write is taken back first
        let turn = self.state.turn().await;
        self.state.unbroken()?;

        if self.owned && self.exposed {
            self.state.probe().await?;
        }

        // in a task of its own: whoever hears of the commit announces the
        // writes, also if the caller stops waiting
        self.done = true;
        let end = self.end(TxOp::Commit);
        let (state, shared, slot) = (self.state.clone(), self.session.shared.clone(), self._slot.take());
        let (done, result) = oneshot::channel();
        let commit = async move {
            let ended = end.await;
            if ended.is_ok() {
                let changes = std::mem::take(&mut *state.pending.lock().unwrap());
                changes.into_iter().for_each(|change| shared.pubsub.publish(change));
            }

            drop((turn, slot));
            let _ = done.send(ended);
        };

        self.session.shared.runtime.spawn(tracing::Instrument::in_current_span(commit));
        result.await.map_err(|_| Error::new("the runtime stopped during a commit"))?
    }

    /// Rolls back (when rumble opened the transaction) and forgets the writes.
    pub async fn rollback(mut self) -> Result<(), Error> {
        let _turn = self.state.turn().await;
        self.done = true;
        self.end(TxOp::Rollback).await
    }

    /// Takes the connection out of the transaction, and ends it with `op` when
    /// it is rumble's to end. The connection is kept for the next one.
    fn end(&self, op: TxOp) -> impl Future<Output = Result<(), Error>> + Send + use<> {
        let (state, shared, owned) = (self.state.clone(), self.session.shared.clone(), self.owned);

        async move {
            let Some(mut conn) = state.conn.lock().await.take() else { return Ok(()) };
            if owned {
                conn.exec(state.db.schema(), op.into()).await?;
                shared.tx_connections.give_back(conn);
            }

            Ok(())
        }
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if self.done || !self.owned {
            return;
        }

        tracing::debug!("transaction dropped without commit: rolling back");
        let (end, slot) = (self.end(TxOp::Rollback), self._slot.take());
        self.session.shared.runtime.spawn(async move {
            let _ = end.await;
            drop(slot);
        });
    }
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

    /// What a statement waits for while a write runs.
    gate: Option<Gate>,
}

/// Toasty's transactions inside ours are savepoints.
const SAVEPOINT: &str = "rumble";

#[async_trait]
impl Connection for PinnedConnection {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> toasty_core::Result<ExecResponse> {
        let _quiet = match &self.gate {
            Some(gate) => Some(gate.read().await),
            None => None,
        };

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
