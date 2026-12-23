//! Query subscriptions: run once, then again after each change that concerns
//! the result.

use super::*;
use crate::pubsub::{Change, ChangeKind};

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
                let by_key = relation.target_fields == meta.model(relation.target).primary_key;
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
        into.insert((m.name.clone(), crate::loader::key_text(&row.key(&m.primary_key))));

        for related in row.related.values() {
            match related {
                crate::loader::Related::One(Some(r)) => held(meta, std::slice::from_ref(r), into),
                crate::loader::Related::One(None) => {}
                crate::loader::Related::Many(rs) => held(meta, rs, into),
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
        )
            -> futures_util::future::BoxFuture<'a, Result<(FieldValue<'a>, Vec<Arc<Row>>), async_graphql::Error>>
        + Send
        + Sync
        + 'a,
>;

/// Asks whether one of the rows can enter a root list.
pub(super) type Ask<'a> = Arc<
    dyn Fn(Arc<Session>, SelectionField<'a>, Vec<String>) -> futures_util::future::BoxFuture<'a, bool>
        + Send
        + Sync
        + 'a,
>;

struct LiveState<'a> {
    session: Arc<Session>,
    rx: tokio::sync::broadcast::Receiver<Arc<Change>>,
    index: usize,

    /// Results the subscriber got from shared runs before this one.
    earlier: usize,

    /// Goes on after an earlier execution: waits for a change first.
    resumed: bool,

    parked: crate::multiplex::Parked,
    held: HashSet<(String, String)>,
    watch: Arc<Watch>,
    run: Run<'a>,
    ask: Option<Ask<'a>>,
    field: SelectionField<'a>,
}

impl<'a> LiveState<'a> {
    /// Waits for a change that concerns the result; `false` when the
    /// engine is gone. The changes arriving within the debounce window
    /// after the first one cause one run, and list probes for their rows
    /// go to Postgres as one query.
    async fn next_change(&mut self) -> bool {
        use tokio::sync::broadcast::error::RecvError;

        let mut asks = Vec::new();
        loop {
            let first = match self.rx.recv().await {
                Ok(change) => self.judge(&change, &mut asks),
                Err(RecvError::Lagged(_)) => return true,
                Err(RecvError::Closed) => return false,
            };

            if first == Some(false) {
                continue;
            }

            let gathered = self.gather(&mut asks).await;
            let run = first == Some(true) || gathered;
            if run {
                return true;
            }

            let ask = self.ask.clone().expect("lists ask");
            let entered = ask(self.session.clone(), self.field, std::mem::take(&mut asks)).await;
            tracing::debug!(entered, "query subscription probed whether changed rows enter its list");

            if entered {
                return true;
            }
        }
    }

    /// `Some(true)` when the change needs a run, `Some(false)` when it
    /// doesn't concern the result, `None` when its rows went to `asks`.
    fn judge(&self, change: &Change, asks: &mut Vec<String>) -> Option<bool> {
        match verdict(&self.watch, &self.held, change) {
            Verdict::Skip => Some(false),
            Verdict::Run(reason) => {
                tracing::debug!(model = %change.model, reason, "query subscription runs again");
                Some(true)
            }
            Verdict::Ask(keys) => {
                asks.extend(keys);
                None
            }
        }
    }

    /// Waits out the debounce window and takes in what arrived meanwhile;
    /// `true` when one of those changes needs a run.
    async fn gather(&mut self, asks: &mut Vec<String>) -> bool {
        use tokio::sync::broadcast::error::TryRecvError;

        if let (Some(window), Some(sleep)) = (self.session.inner.debounce, &self.session.inner.sleep) {
            sleep(window).await;
        }

        let mut run = false;
        loop {
            match self.rx.try_recv() {
                Ok(change) => run |= self.judge(&change, asks) == Some(true),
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

        let resume = ctx.ctx.data_opt::<crate::multiplex::Resume>();
        let parked = resume.map(|r| r.parked.clone()).unwrap_or_default();
        let listening = parked.lock().unwrap().take();

        // subscribe before the first run so no change slips through
        let state = LiveState {
            resumed: listening.is_some(),
            rx: listening.unwrap_or_else(|| session.inner.pubsub.subscribe()),
            session,
            index: 0,
            earlier: resume.map_or(0, |r| r.earlier),
            parked,
            held: HashSet::new(),
            watch: Arc::new(watch),
            run,
            ask,
            field,
        };

        Ok(futures_util::stream::unfold(state, |mut s| async move {
            if s.index == usize::MAX {
                return None;
            }

            if s.index > 0 || s.resumed {
                if !s.next_change().await {
                    return None;
                }

                if let Err(e) = s.session.renew().await {
                    // the caller lost its context: end with the reason
                    s.index = usize::MAX;
                    return Some((Err(gql_err(e)), s));
                }
            }

            let event = crate::telemetry::span!("graphql.subscribe.event", rumble.subscription.event_index = s.earlier + s.index);
            let item = tracing::Instrument::instrument((s.run)(s.session.clone(), s.field), event.clone()).await;
            let item = match item {
                Ok((value, rows)) => {
                    s.held.clear();
                    held(s.session.meta(), &rows, &mut s.held);
                    Ok(value)
                }
                Err(e) => {
                    crate::telemetry::fail(&event, &e.message);

                    if s.watch.single.is_some() && super::is_not_found(&e) {
                        let unused = s.rx.resubscribe();
                        *s.parked.lock().unwrap() = Some(std::mem::replace(&mut s.rx, unused));
                    }

                    Err(e)
                }
            };

            s.index += 1;
            Some((item, s))
        }))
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
