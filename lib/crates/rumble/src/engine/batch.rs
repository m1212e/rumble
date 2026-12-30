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
//! so Postgres plans once and the engine makes one round trip. The reads of
//! resolvers, whose statements return a row for each of theirs, become a list
//! in one text for that.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use toasty_core::driver::operation::TypedValue;
use tokio::sync::oneshot;

use crate::engine::heavy::Text;
use crate::engine::shared::Shared;
use crate::engine::{Error, ErrorCode, text_rows};

/// Which reads go to the database together, and how long they wait for each
/// other. Turn all of it off with `false` in place of these options.
#[derive(Debug, Clone)]
#[cfg_attr(
    feature = "typescript",
    derive(serde::Deserialize, serde::Serialize, tsify::Tsify),
    serde(rename_all = "camelCase", default)
)]
pub struct SharedReads {
    /// How often other work goes first, such as further requests that came in
    /// at the same moment. It takes microseconds. Default 4. With 0, only
    /// query subscriptions share their reads.
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub turns: usize,

    /// The time that runs of query subscriptions wait on top. One change starts
    /// many of them, each a little later than the other. Default 5 ms. With 0,
    /// they wait only `turns`.
    #[cfg_attr(
        feature = "typescript",
        serde(rename = "subscriptionWindowMs", with = "crate::engine::millis"),
        tsify(optional, type = "number")
    )]
    pub subscription_window: Duration,

    /// Whether reads that differ only in their values, like the rows of two
    /// users, become one statement (default true). Without, only equal ones
    /// share their answer. Turn it off if you mostly read very wide lists from
    /// big tables: Postgres then reads them on several connections at once,
    /// not one after the other on one.
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub merge_parameters: bool,

    /// Whether the reads of your resolvers take part, `findMany` and `findFirst`
    /// of `guarded` (default true). A field that reads for each row of a list then
    /// sends one statement instead of one per row. Turn it off if such fields
    /// read many wide rows each.
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub host_reads: bool,
}

impl Default for SharedReads {
    fn default() -> Self {
        Self { turns: 4, subscription_window: Duration::from_millis(5), merge_parameters: true, host_reads: true }
    }
}

/// A read whose answer is one text.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Read {
    /// Returns one row with one text column.
    pub statement: Text,

    /// Returns the items of the list that `statement` answers with, a row for
    /// each. Postgres has less work with it, so it runs when nobody shares it.
    pub items: Option<String>,
}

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

/// What reads have in common that wait for each other.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    /// The caller who must not share it with others, see
    /// [`crate::engine::Callers::apart`].
    caller: Option<u64>,

    read: Read,

    /// The parameters, unless different ones go together.
    params: Option<String>,
}

/// The callers waiting for each statement.
type Pending = Mutex<HashMap<Key, Vec<Waiting>>>;

pub(crate) struct Batcher {
    pub options: SharedReads,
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
    pub fn new(options: SharedReads) -> Self {
        Self { options, pending: Default::default() }
    }

    /// The text that `read` returns for `params`.
    /// Runs of query subscriptions wait longer for others, since each group
    /// wakes from a timer of its own.
    pub async fn read(
        &self,
        shared: &Shared,
        read: Read,
        params: Vec<TypedValue>,
        is_subscription: bool,
    ) -> Result<String, Error> {
        use futures_util::future::{Either, select};

        // before the channel, so it runs once the receiver is gone
        let own_params = (!self.options.merge_parameters).then(|| format!("{params:?}"));
        let key = Key { caller: shared.caller_apart(), read, params: own_params };
        let read = &key.read;
        let _forget = ForgetGone { pending: &self.pending, key: &key };
        let (reply, rx) = oneshot::channel();
        let waiting = Waiting { params: params.clone(), reply };
        self.pending.lock().unwrap().entry(key.clone()).or_default().push(waiting);

        // every caller waits, then runs whatever is queued for the statement
        // by then; the first to get there answers the others. No caller
        // depends on another one staying alive: a cancelled request (a
        // client gone, a timeout) leaves its queue to the next.
        let wait = Box::pin(async move {
            for _ in 0..self.options.turns {
                shared.runtime.turn().await;
            }

            let window = self.options.subscription_window;
            if is_subscription && !window.is_zero() {
                shared.runtime.sleep(window).await;
            }
        });

        let rx = match select(rx, wait).await {
            Either::Left((answer, _)) => return answer_or_alone(shared, read, params, answer).await,
            Either::Right(((), rx)) => rx,
        };

        let batch = self.pending.lock().unwrap().remove(&key).unwrap_or_default();
        run(shared, read, batch).await;

        let answer = rx.await;
        answer_or_alone(shared, read, params, answer).await
    }
}

/// The answer of a batched read, or the read alone when the caller
/// running the batch went away before answering.
async fn answer_or_alone(
    shared: &Shared,
    read: &Read,
    params: Vec<TypedValue>,
    answer: Result<Result<String, Error>, oneshot::error::RecvError>,
) -> Result<String, Error> {
    match answer {
        Ok(result) => result,
        Err(_) => alone(shared, read, params).await,
    }
}

/// Answers everyone in `batch`, with as few statements as possible.
async fn run(shared: &Shared, read: &Read, batch: Vec<Waiting>) {
    for sets in by_types(distinct(batch)) {
        let width = sets[0].params.len().max(1);
        let mut sets = sets.into_iter().peekable();
        while sets.peek().is_some() {
            let chunk = sets.by_ref().take((MAX_PARAMS / width).max(1)).collect();
            run_together(shared, read, chunk).await;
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
async fn run_together(shared: &Shared, read: &Read, sets: Vec<ParamSet>) {
    if sets.len() > 1 {
        match many(shared, &read.statement, sets.iter().map(|s| s.params.clone()).collect()).await {
            Ok(texts) => {
                for (set, text) in sets.into_iter().zip(texts) {
                    set.answer(Ok(text));
                }

                return;
            }
            // alone, each would take as long again
            Err(e) if e.code() == Some(ErrorCode::Timeout) => {
                sets.into_iter().for_each(|set| set.answer(Err(e.clone())));
                return;
            }
            Err(e) => tracing::warn!(error = %e, "a batch of {} reads failed, running each alone", sets.len()),
        }
    }

    // alone, or the batch failed: each set on its own, so one caller's failing
    // read does not fail the others
    for set in sets {
        let result = alone(shared, read, set.params.clone()).await;
        set.answer(result);
    }
}

async fn alone(shared: &Shared, read: &Read, params: Vec<TypedValue>) -> Result<String, Error> {
    let Some(items) = &read.items else {
        return text_rows::only(shared.texts(&read.statement, params).await?);
    };

    let items = Text { sql: items.clone(), heavy: read.statement.heavy };
    Ok(format!("[{}]", shared.texts(&items, params).await?.join(",")))
}

async fn many(shared: &Shared, statement: &Text, sets: Vec<Vec<TypedValue>>) -> Result<Vec<String>, Error> {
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
    let inner = renumber(&statement.sql, "rumble_batch.p");
    let batched = format!(
        "SELECT ({inner}) FROM (VALUES {}) rumble_batch({}) ORDER BY rumble_batch.i",
        values.join(", "),
        columns.join(", ")
    );

    let batched = Text { sql: batched, heavy: statement.heavy };
    let texts = shared.texts(&batched, sets.into_iter().flatten().collect()).await?;
    if texts.len() != n {
        return Err(Error::new("a batched read returned another number of rows"));
    }

    Ok(texts)
}

/// `$3` becomes `<prefix>3`. The planner puts no user text in its SQL
/// (values are parameters), so every `$` followed by digits is one.
fn renumber(sql: &str, prefix: &str) -> String {
    let mut parts = sql.split('$');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        out.push_str(if part.starts_with(|c: char| c.is_ascii_digit()) { prefix } else { "$" });
        out.push_str(part);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callers_that_went_away_leave_no_queue() {
        let pending = Pending::default();
        let read = Read { statement: Text { sql: "a".into(), heavy: false }, items: None };
        let key = Key { caller: None, read, params: None };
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
