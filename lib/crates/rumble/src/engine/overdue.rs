//! Ends reads that take too long in Postgres as well.
//!
//! Nobody waits for a read after the query timeout, but Postgres goes on with
//! it, and it keeps its connection. A `statement_timeout` would cost every
//! read a transaction, three round trips. So reads start with a comment that
//! says how long they may take, and one that takes longer has Postgres cancel
//! all that are overdue, by that comment. This runs besides the pool, whose
//! connections may all be busy with them.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::future::{Either, select};
use toasty_core::driver::ConnectContext;
use toasty_core::driver::operation::{RawSql, RawSqlRet, TypedValue};

use crate::engine::{BoxFuture, Error, ErrorCode, Runtime, text_rows};

/// Runs a statement on a new connection besides the pool.
pub type RunApart = Arc<dyn Fn(String) -> BoxFuture<Result<(), Error>> + Send + Sync>;

/// [`RunApart`] with the driver of `db`.
pub(crate) fn with_driver(db: toasty::Db) -> RunApart {
    Arc::new(move |sql| {
        let db = db.clone();
        Box::pin(async move {
            let mut connection = db.driver().connect(&ConnectContext::default()).await?;
            let statement = RawSql { sql, params: vec![], ret: RawSqlRet::None };
            connection.exec(db.schema(), statement.into()).await?;
            Ok(())
        })
    })
}

/// How much later than the timeout a read is ended: the time it took to reach
/// Postgres does not count there.
const MARGIN: Duration = Duration::from_millis(250);

const MARK: &str = "/* rumble read, at most ";

/// What a read starts with.
fn mark(timeout: Duration) -> String {
    format!("{MARK}{} ms */ ", timeout.as_millis())
}

/// The statement behind the mark, if it has one.
pub(crate) fn unmarked(sql: &str) -> &str {
    let marked = sql.strip_prefix(MARK).and_then(|rest| rest.split_once("*/ "));
    marked.map_or(sql, |(_, statement)| statement)
}

/// Runs the reads that may be ended.
pub(crate) struct Overdue {
    pub timeout: Duration,
    pub run_apart: RunApart,
    pub runtime: Runtime,

    /// Held while Postgres is asked: once ends all that are overdue.
    asking: Arc<tokio::sync::Mutex<()>>,
}

impl Overdue {
    pub fn new(timeout: Duration, run_apart: RunApart, runtime: Runtime) -> Self {
        Self { timeout, run_apart, runtime, asking: Arc::default() }
    }

    /// The rows of a read, or a `TIMEOUT` once it is overdue.
    pub async fn texts(
        &self,
        mut db: Box<dyn toasty::Executor>,
        sql: &str,
        params: Vec<TypedValue>,
    ) -> Result<Vec<String>, Error> {
        let sql = mark(self.timeout) + sql;
        let read = Box::pin(async move { text_rows::texts(&mut *db, sql, params).await });
        let stop = Box::pin(self.stop());
        let read = async move {
            match select(read, stop).await {
                Either::Left((texts, _)) => texts,
                Either::Right((never, _)) => match never {},
            }
        };

        Attended { read: Some(Box::pin(read)), runtime: self.runtime.clone() }.await
    }

    /// Ends what is overdue when the read that starts now is, and again as long
    /// as it runs: it may have waited for a connection.
    fn stop(&self) -> impl Future<Output = std::convert::Infallible> + Send + use<> {
        let (timeout, sleep) = (self.timeout, self.runtime.sleep.clone());
        let (run_apart, asking) = (self.run_apart.clone(), self.asking.clone());
        async move {
            loop {
                sleep(timeout + MARGIN).await;
                let _turn = asking.lock().await;
                if let Err(e) = run_apart(cancel_overdue(timeout)).await {
                    tracing::warn!(error = %e, "could not end a read that takes too long");
                }
            }
        }
    }
}

/// Cancels the reads of this role that run for longer than `timeout`, those of
/// other instances included: nobody waits for them either.
fn cancel_overdue(timeout: Duration) -> String {
    format!(
        "SELECT pg_cancel_backend(pid) FROM pg_stat_activity \
         WHERE usename = current_user AND datname = current_database() AND state = 'active' \
         AND starts_with(query, '{}') AND query_start < clock_timestamp() - interval '{} ms'",
        mark(timeout),
        timeout.as_millis()
    )
}

/// SQL that sets one of Postgres' timeouts until the transaction ends. A shorter
/// one of the host stays.
pub(crate) fn at_most(setting: &str, timeout: Duration) -> String {
    // 0 is no timeout
    let timeout = timeout.as_millis().clamp(1, i32::MAX as u128);
    let current = format!("extract(epoch FROM current_setting('{setting}')::interval) * 1000");
    format!("set_config('{setting}', least(nullif({current}, 0), {timeout})::int::text, true)")
}

/// The error of a read that was cancelled is a timeout.
pub(crate) fn as_timeout(e: Error) -> Error {
    // SQLSTATE 57014 has no field in the drivers' errors
    if e.is_internal() && e.message().contains("canceling statement due to") {
        return Error::new("the query took too long").with_code(ErrorCode::Timeout);
    }

    e
}

/// A read that goes on in the background when nobody waits for it any more:
/// it keeps its connection until it ends, and is ended when it is overdue.
struct Attended {
    read: Option<BoxFuture<Result<Vec<String>, Error>>>,
    runtime: Runtime,
}

impl Future for Attended {
    type Output = Result<Vec<String>, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let read = self.read.as_mut().expect("not polled again after it is done");
        let result = std::task::ready!(read.as_mut().poll(cx));
        self.read = None;
        Poll::Ready(result)
    }
}

impl Drop for Attended {
    fn drop(&mut self) {
        if let Some(read) = self.read.take() {
            self.runtime.spawn(async move { drop(read.await) });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_comes_off_again() {
        assert_eq!(unmarked(&(mark(Duration::from_secs(30)) + "SELECT '*/ '")), "SELECT '*/ '");
        assert_eq!(unmarked("SELECT 1"), "SELECT 1");
        assert_eq!(unmarked("/* mine */ SELECT 1"), "/* mine */ SELECT 1");
    }
}
