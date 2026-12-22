//! Reads with the same statement, sent at the same moment, go to Postgres
//! as one.
//!
//! When a change reaches many query subscriptions at once (a whole conference
//! following one speakers list), each group runs the same planned SQL, only
//! with other parameters, the caller's id in a rule for instance. Each read
//! of a statement waits a few scheduler turns for others; the first done
//! waiting runs what is queued: equal parameter sets once, different ones
//! (of the same parameter types) together as
//!
//! ```sql
//! SELECT (<statement, $n read from b.pn>) FROM (VALUES ($1, $2), ($3, $4)) b(p1, p2) ORDER BY b.i
//! ```
//!
//! so Postgres plans once and the engine makes one round trip.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::Duration;

use toasty::stmt::Value;
use toasty_core::driver::operation::TypedValue;
use toasty_core::stmt::Type;
use tokio::sync::oneshot;

use crate::error::Error;

/// Scheduler turns the first read of a statement waits for others.
const TURNS: usize = 4;

/// How long query subscription runs wait for others of the same statement.
pub(crate) const SUBSCRIPTION_WINDOW: Duration = Duration::from_millis(5);

/// At most this many parameter sets in one statement (Postgres takes up to
/// 65535 parameters).
const MAX_PARAMS: usize = 30_000;

type Reply = oneshot::Sender<Result<String, Error>>;

#[derive(Default)]
pub(crate) struct Batcher {
    pending: Mutex<HashMap<String, Vec<(Vec<TypedValue>, Reply)>>>,
}

impl Batcher {
    /// The text the statement `sql` (one row, one text column) returns for
    /// `params`.
    /// `window`, if given, is how long the first read waits for others
    /// besides the scheduler turns: query subscription runs pass one, since each
    /// group wakes from a timer of its own.
    pub async fn read(
        &self,
        db: &toasty::Db,
        sql: String,
        params: Vec<TypedValue>,
        window: Option<(&crate::webhook::Sleep, Duration)>,
    ) -> Result<String, Error> {
        use futures_util::future::{Either, select};

        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().entry(sql.clone()).or_default().push((params.clone(), tx));

        // every caller waits, then runs whatever is queued for the statement
        // by then; the first to get there answers the others. No caller
        // depends on another one staying alive: a cancelled request (a
        // client gone, a timeout) leaves its queue to the next.
        let wait = Box::pin(async move {
            for _ in 0..TURNS {
                YieldNow(false).await;
            }

            if let Some((sleep, duration)) = window {
                sleep(duration).await;
            }
        });

        let rx = match select(rx, wait).await {
            Either::Left((answer, _)) => return self.answer(db, &sql, params, answer).await,
            Either::Right(((), rx)) => rx,
        };

        let batch = self.pending.lock().unwrap().remove(&sql).unwrap_or_default();
        if !batch.is_empty() {
            run(db, &sql, batch).await;
        }

        let answer = rx.await;
        self.answer(db, &sql, params, answer).await
    }

    /// The answer of a batched read, or the read alone when the caller
    /// running the batch went away before answering.
    async fn answer(
        &self,
        db: &toasty::Db,
        sql: &str,
        params: Vec<TypedValue>,
        answer: Result<Result<String, Error>, oneshot::error::RecvError>,
    ) -> Result<String, Error> {
        match answer {
            Ok(result) => result,
            Err(_) => one(db, sql, params).await,
        }
    }
}

async fn run(db: &toasty::Db, sql: &str, batch: Vec<(Vec<TypedValue>, Reply)>) {
    // equal parameters, equal results: run each set once
    let mut sets: Vec<(Vec<TypedValue>, Vec<Reply>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (params, reply) in batch {
        let key = format!("{params:?}");
        match index.get(&key) {
            Some(&i) => sets[i].1.push(reply),
            None => {
                index.insert(key, sets.len());
                sets.push((params, vec![reply]));
            }
        }
    }

    // one statement per parameter types: a VALUES column takes one type
    // (a null typed as text next to integers would fail the statement)
    let mut by_types: Vec<(String, Vec<(Vec<TypedValue>, Vec<Reply>)>)> = Vec::new();
    for set in sets {
        let types = format!("{:?}", set.0.iter().map(|p| &p.ty).collect::<Vec<_>>());
        match by_types.iter_mut().find(|(t, _)| *t == types) {
            Some((_, group)) => group.push(set),
            None => by_types.push((types, vec![set])),
        }
    }

    for (_, sets) in by_types {
        let per_set = sets.first().map(|(p, _)| p.len().max(1)).unwrap_or(1);
        let mut sets = sets.into_iter().peekable();
        while sets.peek().is_some() {
            let chunk: Vec<_> = sets.by_ref().take((MAX_PARAMS / per_set).max(1)).collect();
            let results = match chunk.len() {
                1 => None,
                _ => many(db, sql, chunk.iter().map(|(p, _)| p.clone()).collect()).await.ok(),
            };

            match results {
                Some(texts) => {
                    for ((_, replies), text) in chunk.into_iter().zip(texts) {
                        for reply in replies {
                            let _ = reply.send(Ok(text.clone()));
                        }
                    }
                }
                // alone, or the batch failed: each set on its own, so one
                // caller's failing read does not fail the others
                None => {
                    for (params, replies) in chunk {
                        let result = one(db, sql, params).await;
                        for reply in replies {
                            let _ = reply.send(result.clone());
                        }
                    }
                }
            }
        }
    }
}

async fn one(db: &toasty::Db, sql: &str, params: Vec<TypedValue>) -> Result<String, Error> {
    let mut query = toasty::sql::query(sql.to_string()).column_types([Type::String]);
    for p in params {
        query = query.bind_typed(p.value, p.ty);
    }

    let rows = query.exec(&mut db.clone()).await.map_err(Error::from)?;
    rows.into_iter().next().and_then(text).ok_or_else(|| Error::new("unexpected plan result"))
}

async fn many(db: &toasty::Db, sql: &str, sets: Vec<Vec<TypedValue>>) -> Result<Vec<String>, Error> {
    let n = sets.len();
    let width = sets[0].len();
    let mut values = Vec::with_capacity(n);
    let mut next = 0;
    for i in 0..n {
        let mut row = vec![i.to_string()];
        for _ in 0..width {
            next += 1;
            row.push(format!("${next}"));
        }

        values.push(format!("({})", row.join(", ")));
    }

    let columns: Vec<String> = std::iter::once("i".to_string()).chain((1..=width).map(|j| format!("p{j}"))).collect();
    let inner = renumber(sql, "rumble_batch.p");
    let batched = format!(
        "SELECT ({inner}) FROM (VALUES {}) rumble_batch({}) ORDER BY rumble_batch.i",
        values.join(", "),
        columns.join(", ")
    );

    let mut query = toasty::sql::query(batched).column_types([Type::String]);
    for set in sets {
        for p in set {
            query = query.bind_typed(p.value, p.ty);
        }
    }

    let rows = query.exec(&mut db.clone()).await.map_err(Error::from)?;
    let texts: Vec<String> = rows.into_iter().filter_map(text).collect();
    if texts.len() != n {
        return Err(Error::new("a batched read returned another number of rows"));
    }

    Ok(texts)
}

fn text(row: Value) -> Option<String> {
    match row {
        Value::Record(r) => match r.fields.into_iter().next() {
            Some(Value::String(s)) => Some(s),
            _ => None,
        },
        _ => None,
    }
}

/// `$3` becomes `<prefix>3`. The planner puts no user text in its SQL
/// (values are parameters), so every `$` followed by digits is one.
fn renumber(sql: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(sql.len() + 64);
    let mut chars = sql.char_indices().peekable();
    while let Some((_, c)) = chars.next() {
        if c == '$' && chars.peek().is_some_and(|(_, d)| d.is_ascii_digit()) {
            out.push_str(prefix);

            while let Some((_, d)) = chars.peek().copied().filter(|(_, d)| d.is_ascii_digit()) {
                out.push(d);
                chars.next();
            }
        } else {
            out.push(c);
        }
    }

    out
}

/// Gives other tasks a turn.
struct YieldNow(bool);

impl Future for YieldNow {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }

        self.0 = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn renumbers_parameters() {
        assert_eq!(super::renumber("a = $1 AND b IN ($2, $10)", "x.p"), "a = x.p1 AND b IN (x.p2, x.p10)");
    }
}
