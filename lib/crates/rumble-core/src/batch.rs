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

use crate::shared::Shared;
use crate::{Error, Runtime};

/// Scheduler turns the first read of a statement waits for others.
const TURNS: usize = 4;

/// How long query subscription runs wait for others of the same statement.
pub(crate) const SUBSCRIPTION_WINDOW: Duration = Duration::from_millis(5);

/// At most this many parameter sets in one statement (Postgres takes up to
/// 65535 parameters).
const MAX_PARAMS: usize = 30_000;

type Reply = oneshot::Sender<Result<String, Error>>;

/// A caller waiting for the answer to its parameters.
struct Waiting {
    params: Vec<TypedValue>,
    reply: Reply,
}

/// Equal parameters, and everyone who asked with them.
struct ParamSet {
    params: Vec<TypedValue>,
    replies: Vec<Reply>,
}

impl ParamSet {
    fn answer(self, result: Result<String, Error>) {
        for reply in self.replies {
            let _ = reply.send(result.clone());
        }
    }
}

/// A statement, and the caller who must not share it with others (see
/// [`crate::Callers::apart`]).
type Key = (Option<u64>, String);

/// The callers waiting for each statement.
type Pending = Mutex<HashMap<Key, Vec<Waiting>>>;

#[derive(Default)]
pub(crate) struct Batcher {
    pending: Pending,
}

/// Drops the callers of a statement that went away, so a read all of them
/// gave up on does not stay queued.
struct ForgetGone<'a> {
    pending: &'a Pending,
    key: &'a Key,
}

impl Drop for ForgetGone<'_> {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().unwrap();
        let Some(waiting) = pending.get_mut(self.key) else { return };
        waiting.retain(|w| !w.reply.is_closed());

        if waiting.is_empty() {
            pending.remove(self.key);
        }
    }
}

impl Batcher {
    /// The text the statement `sql` (one row, one text column) returns for
    /// `params`. `window`, if given, is how long the first read waits for
    /// others besides the scheduler turns: query subscription runs pass one,
    /// since each group wakes from a timer of its own.
    pub async fn read(
        &self,
        shared: &Shared,
        sql: String,
        params: Vec<TypedValue>,
        window: Option<(&Runtime, Duration)>,
    ) -> Result<String, Error> {
        use futures_util::future::{Either, select};

        // before the channel, so it runs once the receiver is gone
        let key = (shared.caller_apart(), sql);
        let sql = &key.1;
        let _forget = ForgetGone { pending: &self.pending, key: &key };
        let (reply, rx) = oneshot::channel();
        let waiting = Waiting { params: params.clone(), reply };
        self.pending.lock().unwrap().entry(key.clone()).or_default().push(waiting);

        // every caller waits, then runs whatever is queued for the statement
        // by then; the first to get there answers the others. No caller
        // depends on another one staying alive: a cancelled request (a
        // client gone, a timeout) leaves its queue to the next.
        let wait = Box::pin(async move {
            for _ in 0..TURNS {
                YieldNow(false).await;
            }

            if let Some((runtime, duration)) = window {
                runtime.sleep(duration).await;
            }
        });

        let rx = match select(rx, wait).await {
            Either::Left((answer, _)) => return self.answer(shared, sql, params, answer).await,
            Either::Right(((), rx)) => rx,
        };

        let batch = self.pending.lock().unwrap().remove(&key).unwrap_or_default();
        run(shared, sql, batch).await;

        let answer = rx.await;
        self.answer(shared, sql, params, answer).await
    }

    /// The answer of a batched read, or the read alone when the caller
    /// running the batch went away before answering.
    async fn answer(
        &self,
        shared: &Shared,
        sql: &str,
        params: Vec<TypedValue>,
        answer: Result<Result<String, Error>, oneshot::error::RecvError>,
    ) -> Result<String, Error> {
        match answer {
            Ok(result) => result,
            Err(_) => alone(shared, sql, params).await,
        }
    }
}

/// Answers everyone in `batch`, with as few statements as possible.
async fn run(shared: &Shared, sql: &str, batch: Vec<Waiting>) {
    for sets in by_types(distinct(batch)) {
        let width = sets[0].params.len().max(1);
        let mut sets = sets.into_iter().peekable();
        while sets.peek().is_some() {
            let chunk = sets.by_ref().take((MAX_PARAMS / width).max(1)).collect();
            run_together(shared, sql, chunk).await;
        }
    }
}

/// Equal parameters, equal results: each set once.
fn distinct(batch: Vec<Waiting>) -> Vec<ParamSet> {
    let mut sets: Vec<ParamSet> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for Waiting { params, reply } in batch {
        if reply.is_closed() {
            continue;
        }

        let key = format!("{params:?}");
        match index.get(&key) {
            Some(&i) => sets[i].replies.push(reply),
            None => {
                index.insert(key, sets.len());
                sets.push(ParamSet { params, replies: vec![reply] });
            }
        }
    }

    sets
}

/// Grouped by parameter types: a VALUES column takes one type (a null typed as
/// text next to integers would fail the statement).
fn by_types(sets: Vec<ParamSet>) -> Vec<Vec<ParamSet>> {
    let mut groups: Vec<(String, Vec<ParamSet>)> = Vec::new();
    for set in sets {
        let types = format!("{:?}", set.params.iter().map(|p| &p.ty).collect::<Vec<_>>());
        match groups.iter_mut().find(|(t, _)| *t == types) {
            Some((_, group)) => group.push(set),
            None => groups.push((types, vec![set])),
        }
    }

    groups.into_iter().map(|(_, sets)| sets).collect()
}

/// Runs sets of the same types as one statement.
async fn run_together(shared: &Shared, sql: &str, sets: Vec<ParamSet>) {
    if sets.len() > 1 {
        match many(shared, sql, sets.iter().map(|s| s.params.clone()).collect()).await {
            Ok(texts) => {
                for (set, text) in sets.into_iter().zip(texts) {
                    set.answer(Ok(text));
                }

                return;
            }
            Err(e) => tracing::warn!(error = %e, "a batch of {} reads failed, running each alone", sets.len()),
        }
    }

    // alone, or the batch failed: each set on its own, so one caller's failing
    // read does not fail the others
    for set in sets {
        let result = alone(shared, sql, set.params.clone()).await;
        set.answer(result);
    }
}

async fn alone(shared: &Shared, sql: &str, params: Vec<TypedValue>) -> Result<String, Error> {
    one(&mut *shared.executor().await?, sql, params).await
}

/// Runs a statement returning one row with one text column.
pub(crate) async fn one(db: &mut dyn toasty::Executor, sql: &str, params: Vec<TypedValue>) -> Result<String, Error> {
    let mut rows = texts(db, sql, params).await?;
    rows.pop().ok_or_else(|| Error::new("unexpected plan result"))
}

/// Runs a statement whose rows are one text column each.
pub(crate) async fn texts(
    db: &mut dyn toasty::Executor,
    sql: &str,
    params: Vec<TypedValue>,
) -> Result<Vec<String>, Error> {
    let mut query = toasty::sql::query(sql.to_string()).column_types([Type::String]);
    for p in params {
        query = query.bind_typed(p.value, p.ty);
    }

    let rows = query.exec(db).await.map_err(Error::from)?;
    let rows = rows.into_iter().map(|row| text(row).ok_or_else(|| Error::new("unexpected plan result")));
    rows.collect()
}

async fn many(shared: &Shared, sql: &str, sets: Vec<Vec<TypedValue>>) -> Result<Vec<String>, Error> {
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

    let rows = query.exec(&mut *shared.executor().await?).await.map_err(Error::from)?;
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
    use super::*;

    #[test]
    fn callers_that_went_away_leave_no_queue() {
        let pending = Pending::default();
        let key = (None, "a".to_string());
        let (gone, _) = oneshot::channel();
        let (reply, still_waiting) = oneshot::channel();
        let waiting = |reply| Waiting { params: vec![], reply };
        pending.lock().unwrap().insert(key.clone(), vec![waiting(gone), waiting(reply)]);

        drop(ForgetGone { pending: &pending, key: &key });
        assert_eq!(pending.lock().unwrap()[&key].len(), 1);

        drop(still_waiting);
        drop(ForgetGone { pending: &pending, key: &key });
        assert!(pending.lock().unwrap().is_empty());
    }

    #[test]
    fn renumbers_parameters() {
        assert_eq!(super::renumber("a = $1 AND b IN ($2, $10)", "x.p"), "a = x.p1 AND b IN (x.p2, x.p10)");
    }
}
