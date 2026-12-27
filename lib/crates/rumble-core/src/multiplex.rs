//! Shared query subscriptions: subscriptions whose results can't differ run once
//! and fan their results out.
//!
//! A subscription starts alone. After its first result its session knows
//! what the result depended on: the abilities it resolved, and whether host
//! code saw the context (custom fields, app filters). When no host code did,
//! the request plus the resolved abilities form a key (see
//! [`Session::fingerprint`]), and the subscription joins the group of that
//! key, or starts it. A group runs the operation once, under a session of
//! its own, and every member receives its results. Members whose sessions
//! build their context again (WebSocket, SSE) do so before each result;
//! when their abilities resolve differently then, they leave for another
//! group. The last member to leave stops the group.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use futures_util::future::{AbortHandle, Abortable};
use futures_util::stream::{self, BoxStream};
use futures_util::{FutureExt, StreamExt};
use tokio::sync::watch;

use crate::graphql::server_error;
use crate::session::{Session, Transport};
use crate::telemetry::{self, Parent};
use crate::{Engine, clone_response};

type Response = async_graphql::Response;

/// A request without its data, to run again.
#[derive(Clone)]
pub(crate) struct Spec {
    query: String,
    operation_name: Option<String>,
    variables: async_graphql::Variables,
}

impl Spec {
    pub fn of(request: &async_graphql::Request) -> Self {
        Self {
            query: request.query.clone(),
            operation_name: request.operation_name.clone(),
            variables: request.variables.clone(),
        }
    }

    pub fn request(&self) -> async_graphql::Request {
        let mut r = async_graphql::Request::new(self.query.clone()).variables(self.variables.clone());
        if let Some(name) = &self.operation_name {
            r = r.operation_name(name.clone());
        }

        r
    }

    fn key(&self) -> String {
        format!(
            "{}\u{0}{:?}\u{0}{}",
            self.query,
            self.operation_name,
            serde_json::to_string(&self.variables).unwrap_or_default()
        )
    }
}

/// Changes a subscription follows, handed on when its execution ends.
pub(crate) type Parked = Arc<Mutex<Option<tokio::sync::broadcast::Receiver<Arc<crate::pubsub::Change>>>>>;

/// Data of a request that may go on with a subscription. async-graphql ends
/// an execution at its first error, but one that asks for a missing row waits
/// for the row: it parks what it listens to, and the next execution takes it.
pub(crate) struct Resume {
    /// How many results the subscriber got before this execution.
    pub earlier: usize,
    pub parked: Parked,
}

/// The groups running on this instance.
#[derive(Default)]
pub(crate) struct Groups(Mutex<HashMap<String, Weak<Group>>>);

pub(crate) struct Group {
    results: watch::Receiver<Option<Arc<Run>>>,
    stop: AbortHandle,
}

/// A group's result, with the abilities it ran under (see
/// [`Session::fingerprint`]): the group's session resolves them afresh
/// before each run, with the context of the member that started it, so a
/// member takes a result only when its own abilities still resolve alike.
pub(crate) struct Run {
    response: Response,

    /// `None` when host code saw the context: nobody may take it.
    fingerprint: Option<String>,

    /// The abilities the run resolved, `(model, action)`.
    abilities: std::collections::BTreeSet<(usize, String)>,
}

impl Drop for Group {
    fn drop(&mut self) {
        self.stop.abort();
    }
}

impl Groups {
    pub fn len(&self) -> usize {
        self.0.lock().unwrap().values().filter(|g| g.strong_count() > 0).count()
    }
}

/// One subscription, by itself or in a group.
struct Subscriber {
    engine: Engine,
    session: Arc<Session>,
    spec: Spec,

    /// How many results it got.
    results: usize,
}

enum State {
    Alone(Alone),
    Member(Member),
    Done,
}

/// Running alone until the first result tells whether it may share.
struct Alone {
    stream: BoxStream<'static, Response>,
    first: bool,
    parked: Parked,
}

struct Member {
    /// Kept while the member follows it: the last one to leave stops it.
    _group: Arc<Group>,

    results: watch::Receiver<Option<Arc<Run>>>,
}

impl Subscriber {
    /// Runs alone, after `earlier` results.
    fn alone(&self, earlier: usize, parked: Parked) -> State {
        let resume = Resume { earlier, parked: parked.clone() };
        let request = self.spec.request().data(self.session.clone()).data(resume);
        State::Alone(Alone { stream: self.engine.schema.execute_stream(request).boxed(), first: true, parked })
    }

    /// The next result.
    async fn step(&self, state: State) -> Option<(Response, State)> {
        match state {
            State::Alone(alone) => self.step_alone(alone).await,
            State::Member(member) => self.step_member(member).await,
            State::Done => None,
        }
    }

    async fn step_alone(&self, mut alone: Alone) -> Option<(Response, State)> {
        let response = alone.stream.next().await?;
        if alone.parked.lock().unwrap().is_some() {
            return Some((response, self.alone(self.results + 1, alone.parked)));
        }

        let first = std::mem::replace(&mut alone.first, false);
        if first
            && !response.is_err()
            && let Some(group) = self.engine.join(&self.session, &self.spec).await
        {
            // unseen: the member gets the group's latest result
            // (dropped later if it equals its own)
            let results = group.results.clone();
            return Some((response, State::Member(Member { _group: group, results })));
        }

        Some((response, State::Alone(alone)))
    }

    async fn step_member(&self, mut member: Member) -> Option<(Response, State)> {
        member.results.changed().await.ok()?;

        let run = member.results.borrow_and_update().clone()?;
        if let Err(e) = self.session.renew().await {
            return Some((Response::from_errors(vec![server_error(e)]), State::Done));
        }

        // an error ended the group
        if !self.may_take(&run).await || run.response.is_err() {
            // run alone again, and maybe join another group
            drop(member);
            return Box::pin(self.step(self.alone(self.results, Parked::default()))).await;
        }

        Some((clone_response(&run.response), State::Member(member)))
    }

    /// Whether `run` had the abilities this member has now: neither the
    /// member's nor the group's may have changed since it joined.
    async fn may_take(&self, run: &Run) -> bool {
        if self.session.touched().context_dependent || run.fingerprint.is_none() {
            return false;
        }

        self.session.fingerprint_of(&run.abilities).await == run.fingerprint
    }
}

/// The one execution whose results a group shares.
struct GroupRun {
    engine: Engine,
    session: Arc<Session>,
    span: tracing::Span,
    sender: watch::Sender<Option<Arc<Run>>>,

    /// The group's name in [`Groups`].
    key: String,

    /// The abilities members share.
    fingerprint: String,
}

impl GroupRun {
    async fn send_all(self, mut results: BoxStream<'static, Response>) {
        while let Some(mut response) = results.next().await {
            self.span.in_scope(|| self.engine.finish(&self.session.errors, &self.span, &mut response));
            *self.session.errors.lock().unwrap() = Default::default();

            let fingerprint = self.session.fingerprint().await;
            let abilities = self.session.touched().abilities;
            if fingerprint.as_ref() != Some(&self.fingerprint) || response.is_err() {
                // its abilities changed, or the error ends it: no new member may join it,
                // and members leave it with this result
                self.engine.subscriptions.groups.0.lock().unwrap().remove(&self.key);
            }

            if self.sender.send(Some(Arc::new(Run { response, fingerprint, abilities }))).is_err() {
                break;
            }
        }
    }
}

impl Engine {
    /// A subscription that shares its runs with equal ones where it can.
    pub(crate) fn multiplexed(&self, session: Arc<Session>, spec: Spec) -> BoxStream<'static, Response> {
        let subscriber = Subscriber { engine: self.clone(), session, spec, results: 0 };
        let alone = subscriber.alone(0, Parked::default());

        stream::unfold((subscriber, alone), |(mut subscriber, state)| async move {
            let (response, state) = subscriber.step(state).await?;
            subscriber.results += 1;
            Some((response, (subscriber, state)))
        })
        .boxed()
    }

    /// The group for this session's subscription, started if needed;
    /// `None` when it can't share.
    async fn join(&self, session: &Arc<Session>, spec: &Spec) -> Option<Arc<Group>> {
        if !self.subscriptions.multiplex {
            return None;
        }

        let fingerprint = session.fingerprint().await?;
        let key = format!("{}\u{0}{fingerprint}", spec.key());
        let mut groups = self.subscriptions.groups.0.lock().unwrap();
        if let Some(group) = groups.get(&key).and_then(Weak::upgrade) {
            return Some(group);
        }

        groups.retain(|_, g| g.strong_count() > 0);

        tracing::debug!(groups = groups.len() + 1, "query subscription group starts");
        let group = self.start_group(session, spec, key.clone(), fingerprint);
        groups.insert(key, Arc::downgrade(&group));
        Some(group)
    }

    fn start_group(&self, member: &Session, spec: &Spec, key: String, fingerprint: String) -> Arc<Group> {
        // the group's own session: the same context and abilities, but no
        // refresh, so one member's revoked context can't end the others
        // an AI member (over MCP, say) shares runs with AI callers only
        let session = Session::new(self.shared.clone(), member.ctx(), Transport::Shared, None).with_ai(member.is_ai());
        let session = Arc::new(session);
        // the group's runs report under a `graphql.subscribe` span of its own
        // (transport `shared`), a trace that follows from the member that began
        // it, which may end first
        let mut request = spec.request();
        let operation = self.operation(&mut request);
        let span = telemetry::operation_span(&session, &request, operation.as_ref(), Parent::Follows);
        let results = telemetry::in_span(span.clone(), self.schema.execute_stream(request.data(session.clone())));

        let (sender, receiver) = watch::channel(None);
        let (stop, registration) = AbortHandle::new_pair();
        let run = GroupRun { engine: self.clone(), session, span, sender, key, fingerprint };
        self.shared.runtime.spawn(Abortable::new(run.send_all(results), registration).map(drop));
        Arc::new(Group { results: receiver, stop })
    }
}
