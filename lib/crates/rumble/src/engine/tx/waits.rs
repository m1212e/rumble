//! How long writes wait for others: for one of the transactions that may be
//! open at once, and for the rows others have locked.

use std::sync::Arc;

use futures_util::future::{Either, select};
use tokio::sync::{OwnedSemaphorePermit, oneshot};

use super::Transaction;
use crate::engine::overdue::at_most;
use crate::engine::session::Session;
use crate::engine::{Error, ErrorCode, ReadDatabaseError, text_rows};

/// Counts as one open transaction until it is dropped.
pub struct Slot {
    #[expect(dead_code, reason = "given back when dropped")]
    permit: OwnedSemaphorePermit,

    /// Tells the [`watch`](Session::watch) over the slot of its end.
    #[expect(dead_code, reason = "tells when it is dropped")]
    end: oneshot::Sender<()>,
}

impl Session {
    /// Room for one more transaction. Take it before opening a transaction of
    /// your own to [`join`](Self::join), and drop it after the end: rules and
    /// filters that ask the database need a connection meanwhile. Fails with
    /// `TIMEOUT` when none comes free within [`crate::engine::Limits::write_wait`].
    pub async fn slot(&self) -> Result<Slot, Error> {
        let free = self.shared.transactions.slots.clone().acquire_owned();
        let permit = match self.shared.limits.write_wait {
            None => free.await,
            Some(most) => match select(Box::pin(free), self.shared.runtime.sleep(most)).await {
                Either::Left((permit, _)) => permit,
                Either::Right(_) => {
                    return Err(
                        Error::new("too many transactions are open, none ended in time").with_code(ErrorCode::Timeout)
                    );
                }
            },
        };

        let permit = permit.map_err(|e| Error::new(e.to_string()))?;
        Ok(Slot { permit, end: self.watch() })
    }

    /// Warns of a transaction that is open for longer than others wait for one.
    fn watch(&self) -> oneshot::Sender<()> {
        let (end, ended) = oneshot::channel();
        if let Some(most) = self.shared.limits.write_wait {
            let too_long = self.shared.runtime.sleep(most);
            let shared = Arc::downgrade(&self.shared);
            self.shared.runtime.spawn(async move {
                if let Either::Right(_) = select(ended, too_long).await
                    && let Some(shared) = shared.upgrade()
                {
                    shared.warnings.say(&format!(
                        "a transaction is open for more than {} ms: it keeps a connection and the rows it changed \
                         from others",
                        most.as_millis()
                    ));
                }
            });
        }

        end
    }
}

impl Transaction {
    /// Lets no statement of the transaction wait longer for a lock than
    /// [`crate::engine::Limits::write_wait`], those of the host included. A shorter
    /// `lock_timeout` of the host stays.
    pub async fn limit_waits(&self) -> Result<(), Error> {
        let Some(most) = self.session.shared.limits.write_wait else { return Ok(()) };
        let setting = format!("SELECT {}", at_most("lock_timeout", most));
        text_rows::texts(&mut self.state.db.clone(), setting, vec![]).await?;
        Ok(())
    }
}

/// The error of a write in a transaction that others got in the way of, which
/// only the stricter isolation levels have. The host may run it again.
pub(super) fn as_conflict(e: Error, read: ReadDatabaseError) -> Error {
    if e.is_internal() && e.database(read).is_some_and(|error| error.code == "40001") {
        let message = "another transaction changed the same rows at the same time";
        return Error::new(message).with_code(ErrorCode::Conflict).caused_by(e);
    }

    e
}

/// The error of a write that waited too long for a lock is a timeout.
pub(super) fn as_timeout(e: Error) -> Error {
    // SQLSTATE 55P03 has no field in the drivers' errors
    if e.is_internal() && e.message().contains("canceling statement due to lock timeout") {
        return Error::new("another write locks these rows for too long").with_code(ErrorCode::Timeout);
    }

    e
}
