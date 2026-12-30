//! Writes that happen entirely or not at all.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::future::BoxFuture;
use toasty_core::driver::operation::Transaction as TxOp;
use tokio::sync::{OwnedMutexGuard, oneshot};

use super::waits::{as_conflict, as_timeout};
use super::{Transaction, TxState};
use crate::engine::{Error, Session};

/// The savepoint a write inside a transaction runs in.
const WRITE_SAVEPOINT: &str = "rumble_write";

impl Session {
    /// Runs one write in a [`WriteScope`]: kept when it succeeds, rolled
    /// back when it fails. It waits for others at most [`crate::engine::Limits::write_wait`].
    pub(crate) async fn atomically<T>(
        &self,
        write: impl for<'a> FnOnce(&'a Session) -> BoxFuture<'a, Result<T, Error>>,
    ) -> Result<T, Error> {
        let scope = self.write_scope().await?;
        match write(scope.session()).await {
            Ok(value) => {
                scope.commit().await?;
                Ok(value)
            }
            Err(e) => {
                if let Err(rollback) = scope.rollback().await {
                    tracing::error!(error = %rollback, "rolling back a refused write failed");
                }

                Err(as_conflict(as_timeout(e), self.shared.read_database_error))
            }
        }
    }

    /// A scope for one write: rolled back as a whole when a check after
    /// the write fails.
    async fn write_scope(&self) -> Result<WriteScope, Error> {
        match &self.tx {
            Some(tx) => {
                let turn = tx.turn().await;
                tx.op(TxOp::Savepoint(WRITE_SAVEPOINT.into())).await?;

                // the same transaction, collecting the write's changes apart
                let own = TxState::new(tx.db.clone(), tx.conn.clone());
                Ok(WriteScope::Savepoint(Box::new(Savepoint {
                    session: self.in_transaction(own),
                    parent: tx.clone(),
                    turn: Some(turn),
                })))
            }
            None if self.shared.transactions.atomic_writes => Ok(WriteScope::Own(self.open(false).await?)),
            None => Err(Error::new("guarded writes need transactions, which this driver can't open")),
        }
    }
}

/// Where a write runs so that it happens entirely or not at all: a
/// transaction of its own, or a savepoint of the caller's transaction.
enum WriteScope {
    Own(Transaction),
    Savepoint(Box<Savepoint>),
}

impl WriteScope {
    pub fn session(&self) -> &Session {
        match self {
            WriteScope::Own(tx) => tx.session(),
            WriteScope::Savepoint(write) => &write.session,
        }
    }

    /// Keeps the write (announced once the transaction commits).
    pub async fn commit(self) -> Result<(), Error> {
        match self {
            WriteScope::Own(tx) => tx.commit().await,
            WriteScope::Savepoint(write) => write.keep().await,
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
        }
    }
}

/// A write inside the caller's transaction. Dropped without an end (a request
/// that was cancelled), it is taken back in the background; the transaction
/// waits for that before its next write and before it commits. A
/// transaction the host opened is the host's to commit, which can't wait.
struct Savepoint {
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
        let changes = std::mem::take(&mut *own.pending.lock().unwrap());
        self.parent.pending.lock().unwrap().extend(changes);

        self.parent.op(TxOp::ReleaseSavepoint(WRITE_SAVEPOINT.into())).await
    }

    /// Starts taking the write back, once. In a task of its own: stopping
    /// between its statements would leave the savepoint in an unknown state.
    fn undo(&mut self) -> Option<oneshot::Receiver<Result<(), Error>>> {
        let turn = self.turn.take()?;
        let parent = self.parent.clone();
        Some(self.session.shared.runtime.run_detached(async move {
            let undone = parent.undo_write().await;
            if let Err(e) = &undone
                && !parent.is_over().await
            {
                tracing::error!(error = %e, "taking back a write failed");
                parent.broken.store(true, Ordering::Release);
            }

            drop(turn);
            undone
        }))
    }
}

impl Drop for Savepoint {
    fn drop(&mut self) {
        self.undo();
    }
}

impl TxState {
    /// Takes back what ran since the write's savepoint.
    async fn undo_write(&self) -> Result<(), Error> {
        // a cancelled write's last statement may still wait for the
        // connection: one more behind it, so it runs before the rollback
        let _ = self.probe().await;

        self.op(TxOp::RollbackToSavepoint(WRITE_SAVEPOINT.into())).await?;
        self.op(TxOp::ReleaseSavepoint(WRITE_SAVEPOINT.into())).await
    }
}
