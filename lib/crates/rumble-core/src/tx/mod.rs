//! Transactions shared with the host: the engine's reads and writes, the
//! host's own queries (Drizzle in TS, Toasty in Rust) on one connection.
//!
//! A transaction session runs its statements through its own Toasty `Db`
//! over that one connection. Toasty's own transactions inside it (e.g. a
//! cascading delete) become savepoints. Writes are announced to query
//! subscriptions once the transaction commits.

mod pinned;
mod write_scope;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use toasty_core::driver::operation::Transaction as TxOp;
use toasty_core::driver::{ConnectContext, Connection, Driver};
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

use self::pinned::over;
use crate::pubsub::Change;
use crate::{Error, Session};

/// The state a transaction session shares.
pub(crate) struct TxState {
    /// Runs the session's statements.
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

async fn probe(db: &toasty::Db) -> Result<(), Error> {
    toasty::sql::statement("SELECT 1").exec(&mut db.clone()).await?;
    Ok(())
}

impl TxState {
    fn new(db: toasty::Db, conn: SharedConnection) -> Arc<Self> {
        let pending = Mutex::default();
        Arc::new(Self { db, pending, conn, writes: Default::default(), broken: Default::default() })
    }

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
        probe(&self.db).await
    }

    /// Waits for a write that runs. None starts while the turn is held, or
    /// after the connection is gone.
    async fn turn(&self) -> OwnedMutexGuard<()> {
        self.writes.clone().lock_owned().await
    }

    fn refuse_if_broken(&self) -> Result<(), Error> {
        if self.broken.load(Ordering::Acquire) {
            return Err(Error::new("a refused write could not be taken back: the transaction can't be committed"));
        }

        Ok(())
    }
}

/// A transaction: read and write through [`Transaction::session`] (the
/// caller's abilities) and [`Transaction::db`] (your own Toasty queries).
/// Dropping it without [`Transaction::commit`] rolls back.
pub struct Transaction {
    session: Arc<Session>,
    state: Arc<TxState>,

    /// Counts against the transactions rumble may have open at once.
    slot: Option<Slot>,

    /// Rumble opened the transaction, not the host.
    owned: bool,

    /// The host has statements of its own in it.
    exposed: bool,

    /// It was committed or rolled back: dropping it does nothing more.
    done: bool,

    /// See [`Transaction::db`].
    host_db: tokio::sync::OnceCell<toasty::Db>,
}

/// Counts as one open transaction until it is dropped.
pub struct Slot(#[expect(dead_code, reason = "given back when dropped")] OwnedSemaphorePermit);

/// The transaction's connection; taken out when it ends, so handles that
/// outlive the transaction fail instead of running outside it.
type SharedConnection = Arc<tokio::sync::Mutex<Option<Box<dyn Connection>>>>;

/// How many idle transaction connections stay open.
const IDLE: usize = 8;

/// What the transactions of an engine share.
pub(crate) struct Transactions {
    /// Connections kept for the next transaction, so each one does not open a
    /// connection of its own.
    idle: Mutex<Vec<Box<dyn Connection>>>,

    /// How many more rumble may have open at once.
    slots: Arc<Semaphore>,

    /// Writes run in a transaction (see [`crate::Builder::atomic_writes`]).
    pub atomic_writes: bool,
}

impl Transactions {
    /// Each transaction holds a connection of `driver`. One stays free for the
    /// rules and filters that ask the database while a transaction waits for
    /// them.
    pub fn new(driver: &dyn Driver, atomic_writes: bool) -> Self {
        let slots = driver.max_connections().unwrap_or(10).saturating_sub(1).max(1);
        Self { idle: Mutex::default(), slots: Arc::new(Semaphore::new(slots)), atomic_writes }
    }

    fn take(&self) -> Option<Box<dyn Connection>> {
        let mut idle = self.idle.lock().unwrap();
        while let Some(conn) = idle.pop() {
            if conn.is_valid() {
                return Some(conn);
            }
        }

        None
    }

    /// Keeps a connection whose transaction ended.
    fn give_back(&self, conn: Box<dyn Connection>) {
        let mut idle = self.idle.lock().unwrap();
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
        let mut conn = match self.shared.transactions.take() {
            Some(conn) => conn,
            None => self.shared.db.driver().connect(&ConnectContext::default()).await?,
        };

        conn.exec(self.shared.db.schema(), TxOp::start().into()).await?;

        let mut tx = self.transaction_on(conn, exposed).await?;
        tx.owned = true;
        tx.slot = Some(slot);
        Ok(tx)
    }

    /// Room for one more transaction. Take it before opening a transaction of
    /// your own to [`join`](Self::join), and drop it after the end: rules and
    /// filters that ask the database need a connection meanwhile.
    pub async fn slot(&self) -> Result<Slot, Error> {
        let slot = self.shared.transactions.slots.clone().acquire_owned().await;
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
        let state = TxState::new(self.pinned(conn.clone()).await?, conn);

        let session = Arc::new(self.in_transaction(state.clone()));
        Ok(Transaction { session, state, slot: None, owned: false, exposed, done: false, host_db: Default::default() })
    }
}

impl Transaction {
    /// The caller's session inside the transaction.
    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// A Toasty handle inside the transaction, for your own queries. It has a
    /// pool of its own over the connection: rumble's statements run while a
    /// transaction of yours is open on it.
    pub async fn db(&self) -> Result<toasty::Db, Error> {
        self.host_db.get_or_try_init(|| self.session.pinned(self.state.conn.clone())).await.cloned()
    }

    /// Ends the engine's part in a transaction of the host, before the host
    /// commits it (`keep`) or rolls it back: a write that runs is waited for,
    /// and from then on nothing runs. Fails when the transaction can't be
    /// committed.
    pub async fn close(&self, keep: bool) -> Result<(), Error> {
        let _turn = self.state.turn().await;
        if keep && !self.state.is_over().await {
            self.state.refuse_if_broken()?;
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
        self.state.refuse_if_broken()?;

        if self.owned && self.exposed {
            // a transaction of the host that was dropped is rolled back first
            if let Some(db) = self.host_db.get() {
                probe(db).await?;
            }

            self.state.probe().await?;
        }

        // in a task of its own: whoever hears of the commit announces the
        // writes, also if the caller stops waiting
        self.done = true;
        let end = self.end(TxOp::Commit);
        let (state, shared, slot) = (self.state.clone(), self.session.shared.clone(), self.slot.take());
        let commit = async move {
            let ended = end.await;
            if ended.is_ok() {
                let changes = std::mem::take(&mut *state.pending.lock().unwrap());
                changes.into_iter().for_each(|change| shared.publish(change));
            }

            drop((turn, slot));
            ended
        };

        let ended = self.session.shared.runtime.run_detached(tracing::Instrument::in_current_span(commit));
        ended.await.map_err(|_| Error::new("the runtime stopped during a commit"))?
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
                shared.transactions.give_back(conn);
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
        let (end, slot) = (self.end(TxOp::Rollback), self.slot.take());
        self.session.shared.runtime.spawn(async move {
            let _ = end.await;
            drop(slot);
        });
    }
}
