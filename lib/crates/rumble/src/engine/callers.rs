//! Tells a driver who a statement runs for.
//!
//! Toasty runs the statements of all requests on tasks of its own, one per
//! connection. A driver that has to know the request behind a statement, as a
//! host may keep its tenant in task-local state, gets a [`marker`] on the same
//! connection right before it.

use std::sync::Arc;

use toasty::Executor;
use tracing::instrument::WithSubscriber;
use tracing::subscriber::NoSubscriber;

use crate::engine::Error;

/// Set as [`crate::engine::Builder::callers`] with a driver that reads markers.
#[derive(Clone)]
pub struct Callers {
    /// The caller of the running task, if it has one. Never 0.
    pub current: Arc<dyn Fn() -> Option<u64> + Send + Sync>,

    /// Statements of several callers may reach different databases, so reads
    /// and subscriptions of theirs are never answered together.
    pub apart: bool,
}

const MARKER: &str = "-- rumble caller ";

/// The caller of the statements that follow on a connection, when `sql` is a
/// marker; 0 for those of rumble itself. The driver answers it without asking the database.
pub fn marked_caller(sql: &str) -> Option<u64> {
    sql.strip_prefix(MARKER)?.parse().ok()
}

/// What statements outside of transactions run on: `db`, or a connection that
/// knows the caller.
pub(crate) async fn executor(db: &toasty::Db, callers: Option<&Callers>) -> Result<Box<dyn Executor>, Error> {
    match callers {
        None => Ok(Box::new(db.clone())),
        Some(_) => connection(db, callers).await,
    }
}

/// A connection of the pool that knows the caller.
pub(crate) async fn connection(db: &toasty::Db, callers: Option<&Callers>) -> Result<Box<dyn Executor>, Error> {
    let mut connection = db.connection().await?;
    let Some(callers) = callers else {
        return Ok(Box::new(connection));
    };

    // without one as well: the connection still has the caller before
    let caller = (callers.current)().unwrap_or(0);

    let marker = toasty::sql::statement(format!("{MARKER}{caller}"));
    // no statement, so not in traces either
    marker.exec(&mut connection).with_subscriber(NoSubscriber::default()).await?;
    Ok(Box::new(connection))
}
