//! Query subscriptions: run once, then again after each change that concerns
//! the result.

use std::collections::HashSet;
use std::sync::Arc;

use async_graphql::SelectionField;
use async_graphql::dynamic::{FieldValue, ResolverContext, SubscriptionFieldFuture};
use futures_util::future::BoxFuture;
use futures_util::stream;
use toasty_core::schema::app::ModelId;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tracing::Instrument;

use super::{gql_err, is_not_found, session};
use crate::loader::{Related, Row, key_text};
use crate::meta::Meta;
use crate::multiplex::{Parked, Resume};
use crate::pubsub::{Change, ChangeKind};
use crate::session::Session;
use crate::telemetry;

/// What a query subscription reads, to tell which changes concern it.
#[derive(Default)]
struct Watch {
    /// Every model the selection reads.
    models: HashSet<String>,

    /// Models read through a relation whose key is on the related rows
    /// (has many, has one), or limited to some rows: a new or updated row
    /// there may join.
    joinable: HashSet<String>,

    /// The model of a root list: whether a row enters is asked of the
    /// database (see `queries::may_enter`).
    list: Option<String>,

    /// The row a single query asks for, even while it does not exist.
    single: Option<(String, String)>,
}

impl Watch {
    fn new(meta: &Meta, model: ModelId, field: SelectionField<'_>) -> Self {
        let mut watch = Self::default();
        watch.read(meta, model, field);
        watch
    }

    fn read(&mut self, meta: &Meta, model: ModelId, field: SelectionField<'_>) {
        let m = meta.model(model);
        self.models.insert(m.name.clone());

        for child in field.selection_set() {
            if let Some(relation) = m.relation(child.name()) {
                let key = &meta.model(relation.target).primary_key;
                let joined = &relation.target_fields;
                let by_key = joined.len() == key.len() && key.iter().all(|field| joined.contains(field));
                if !by_key || relation.filter.is_some() {
                    self.joinable.insert(meta.model(relation.target).name.clone());
                }

                self.read(meta, relation.target, child);
            }
        }
    }
}

/// The rows a result holds, as `(model, key)`.
fn held(meta: &Meta, rows: &[Arc<Row>], into: &mut HashSet<(String, String)>) {
    for row in rows {
        let m = meta.model(row.model);
        into.insert((m.name.clone(), key_text(&row.key(&m.primary_key))));

        for related in row.related.values() {
            match related {
                Related::One(Some(r)) => held(meta, std::slice::from_ref(r), into),
                Related::One(None) => {}
                Related::Many(rs) => held(meta, rs, into),
            }
        }
    }
}

/// What to do about a change.
enum Verdict {
    Skip,

    /// Run, for this reason.
    Run(&'static str),

    /// Run if one of these rows now passes the list's filter.
    Ask(Vec<String>),
}

fn verdict(watch: &Watch, held: &HashSet<(String, String)>, change: &Change) -> Verdict {
    if !watch.models.contains(&change.model) {
        return Verdict::Skip;
    }

    let Some((kind, keys)) = &change.rows else { return Verdict::Run("rows unknown") };
    let holds = |k: &String| held.contains(&(change.model.clone(), k.clone()));
    if keys.iter().any(holds) {
        return Verdict::Run("holds a changed row");
    }

    if *kind == ChangeKind::Delete {
        return Verdict::Skip;
    }

    if watch.joinable.contains(&change.model) {
        return Verdict::Run("reaches the model through a relation");
    }

    if watch.single.as_ref().is_some_and(|(m, k)| *m == change.model && keys.contains(k)) {
        return Verdict::Run("concerns the row it reads");
    }

    if watch.list.as_deref() == Some(change.model.as_str()) {
        return Verdict::Ask(keys.clone());
    }

    Verdict::Skip
}

pub(super) type Run<'a> = Arc<
    dyn Fn(
            Arc<Session>,
            SelectionField<'a>,
        ) -> BoxFuture<'a, Result<(FieldValue<'a>, Vec<Arc<Row>>), async_graphql::Error>>
        + Send
        + Sync
        + 'a,
>;

/// Asks whether one of the rows can enter a root list.
pub(super) type Ask<'a> =
    Arc<dyn Fn(Arc<Session>, SelectionField<'a>, Vec<String>) -> BoxFuture<'a, bool> + Send + Sync + 'a>;

/// What a query subscription does next.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    /// The first run, which waits for nothing.
    Run,

    /// Another run once a change concerns the result.
    WaitForChange,

    End,
}

/// What a change led to so far.
enum Judged {
    Skip,
    Run,

    /// The database decides: the change's rows went to the probes.
    Probe,
}

struct QuerySubscription<'a> {
    session: Arc<Session>,
    changes: Receiver<Arc<Change>>,
    next: Next,

    /// The number of the next result, over all executions.
    event_index: usize,

    parked: Parked,
    held: HashSet<(String, String)>,
    watch: Watch,
    run: Run<'a>,
    ask: Option<Ask<'a>>,
    field: SelectionField<'a>,
}

impl<'a> QuerySubscription<'a> {
    /// The next result; `None` when the subscription ends.
    async fn result(&mut self) -> Option<Result<FieldValue<'a>, async_graphql::Error>> {
        match self.next {
            Next::End => return None,
            Next::Run => self.next = Next::WaitForChange,
            Next::WaitForChange => {
                if !self.next_change().await {
                    return None;
                }

                if let Err(e) = self.session.renew().await {
                    // the caller lost its context: end with the reason
                    self.next = Next::End;
                    return Some(Err(gql_err(e)));
                }
            }
        }

        let span = telemetry::span!("graphql.subscribe.event", rumble.subscription.event_index = self.event_index);
        self.event_index += 1;

        match (self.run)(self.session.clone(), self.field).instrument(span.clone()).await {
            Ok((value, rows)) => {
                self.held.clear();
                held(self.session.meta(), &rows, &mut self.held);
                Some(Ok(value))
            }
            Err(e) => {
                telemetry::fail(&span, &e.message);

                if self.watch.single.is_some() && is_not_found(&e) {
                    self.park();
                }

                Some(Err(e))
            }
        }
    }

    /// Hands the changes on to the next execution: this one ends with the
    /// error it returns.
    fn park(&mut self) {
        let unused = self.changes.resubscribe();
        *self.parked.lock().unwrap() = Some(std::mem::replace(&mut self.changes, unused));
    }

    /// Waits for a change that concerns the result; `false` when the
    /// engine is gone. The changes arriving within the debounce window
    /// after the first one cause one run, and list probes for their rows
    /// go to Postgres as one query.
    async fn next_change(&mut self) -> bool {
        let mut probes = Vec::new();
        loop {
            let first = match self.changes.recv().await {
                Ok(change) => self.judge(&change, &mut probes),
                Err(RecvError::Lagged(_)) => return true,
                Err(RecvError::Closed) => return false,
            };

            if matches!(first, Judged::Skip) {
                continue;
            }

            let gathered = self.gather(&mut probes).await;
            if matches!(first, Judged::Run) || gathered || self.enters(std::mem::take(&mut probes)).await {
                return true;
            }
        }
    }

    /// Whether one of these rows now enters the list.
    async fn enters(&self, rows: Vec<String>) -> bool {
        let Some(ask) = &self.ask else { return false };
        let entered = ask(self.session.clone(), self.field, rows).await;
        tracing::debug!(entered, "query subscription probed whether changed rows enter its list");
        entered
    }

    fn judge(&self, change: &Change, probes: &mut Vec<String>) -> Judged {
        match verdict(&self.watch, &self.held, change) {
            Verdict::Skip => Judged::Skip,
            Verdict::Run(reason) => {
                tracing::debug!(model = %change.model, reason, "query subscription runs again");
                Judged::Run
            }
            Verdict::Ask(keys) => {
                probes.extend(keys);
                Judged::Probe
            }
        }
    }

    /// Waits out the debounce window and takes in what arrived meanwhile;
    /// `true` when one of those changes needs a run.
    async fn gather(&mut self, probes: &mut Vec<String>) -> bool {
        if let Some(window) = self.session.shared.debounce {
            self.session.shared.runtime.sleep(window).await;
        }

        let mut run = false;
        loop {
            match self.changes.try_recv() {
                Ok(change) => run |= matches!(self.judge(&change, probes), Judged::Run),
                Err(TryRecvError::Lagged(_)) => run = true,
                Err(_) => return run,
            }
        }
    }
}

/// A query subscription: runs once, then again after each change that concerns
/// its result (see [`verdict`]).
pub(super) fn subscription<'a>(
    ctx: ResolverContext<'a>,
    model: ModelId,
    single: Option<String>,
    run: Run<'a>,
    ask: Option<Ask<'a>>,
) -> SubscriptionFieldFuture<'a> {
    SubscriptionFieldFuture::new(async move {
        let session = session(&ctx)?.clone();
        let field = ctx.ctx.field();
        let mut watch = Watch::new(session.meta(), model, field);
        let name = session.meta().model(model).name.clone();
        match single {
            Some(key) => watch.single = Some((name, key)),
            None => watch.list = Some(name),
        }

        let resume = ctx.ctx.data_opt::<Resume>();
        let parked = resume.map(|r| r.parked.clone()).unwrap_or_default();
        let listening = parked.lock().unwrap().take();

        let state = QuerySubscription {
            // one that goes on after an earlier execution had its result
            next: if listening.is_some() { Next::WaitForChange } else { Next::Run },
            // subscribe before the first run so no change slips through
            changes: listening.unwrap_or_else(|| session.shared.pubsub.subscribe()),
            session,
            event_index: resume.map_or(0, |r| r.earlier),
            parked,
            held: HashSet::new(),
            watch,
            run,
            ask,
            field,
        };

        Ok(stream::unfold(state, |mut state| async move { Some((state.result().await?, state)) }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(model: &str, kind: ChangeKind, keys: &[&str]) -> Change {
        Change { model: model.into(), rows: Some((kind, keys.iter().map(|k| k.to_string()).collect())) }
    }

    fn run(v: Verdict) -> &'static str {
        match v {
            Verdict::Skip => "skip",
            Verdict::Run(_) => "run",
            Verdict::Ask(_) => "ask",
        }
    }

    #[test]
    fn verdicts() {
        // users(…) { posts { … } author_of_something }: a list of users with their posts
        let watch = Watch {
            models: ["users", "posts", "orgs"].map(String::from).into(),
            joinable: ["posts"].map(String::from).into(),
            list: Some("users".into()),
            single: None,
        };

        let held: HashSet<(String, String)> =
            [("users", "u1"), ("posts", "p1"), ("orgs", "o1")].map(|(m, k)| (m.into(), k.into())).into();

        let v = |c: Change| run(verdict(&watch, &held, &c));
        assert_eq!(v(Change::any("users")), "run");
        assert_eq!(v(Change::any("comments")), "skip");
        assert_eq!(v(change("users", ChangeKind::Update, &["u1"])), "run");
        assert_eq!(v(change("users", ChangeKind::Delete, &["u2"])), "skip");
        assert_eq!(v(change("users", ChangeKind::Update, &["u2"])), "ask");
        assert_eq!(v(change("users", ChangeKind::Insert, &["u3"])), "ask");
        // a post can join a held user through its foreign key
        assert_eq!(v(change("posts", ChangeKind::Insert, &["p9"])), "run");
        assert_eq!(v(change("posts", ChangeKind::Delete, &["p9"])), "skip");
        // a belongs-to target only changes through the held row pointing at it
        assert_eq!(v(change("orgs", ChangeKind::Update, &["o2"])), "skip");
        assert_eq!(v(change("orgs", ChangeKind::Update, &["o1"])), "run");

        let single = Watch {
            models: ["users"].map(String::from).into(),
            single: Some(("users".into(), "u5".into())),
            ..Default::default()
        };

        // not found yet, then created
        assert_eq!(run(verdict(&single, &HashSet::new(), &change("users", ChangeKind::Insert, &["u5"]))), "run");
        assert_eq!(run(verdict(&single, &HashSet::new(), &change("users", ChangeKind::Insert, &["u6"]))), "skip");
    }
}
