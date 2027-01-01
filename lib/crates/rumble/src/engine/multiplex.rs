//! Shared query subscriptions: subscriptions whose results can't differ run once
//! and fan their results out.
//!
//! A subscription starts alone. After its first result its session knows
//! what the result depended on: the abilities it resolved, and whether host
//! code saw the context (custom fields, app filters). When no host code did,
//! the request plus the resolved abilities form a key (see
//! [`Session::fingerprint`]), and the subscription joins the group of that
//! key, or starts it. A group goes on from the first result of the member that
//! started it, under a session of its own: it runs the operation once for
//! each change, and every member receives its results. Members whose sessions
//! build their context again (WebSocket, SSE) do so before each result;
//! when their abilities resolve differently then, they leave for another
//! group. The last member to leave stops the group.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};

use async_graphql::Response;
use futures_util::future::{AbortHandle, Abortable};
use futures_util::stream::{self, BoxStream};
use futures_util::{FutureExt, StreamExt};
use tokio::sync::{broadcast, watch};

use crate::engine::document::Prepared;
use crate::engine::graphql::{Rows, server_error};
use crate::engine::pubsub::Change;
use crate::engine::session::{Session, UsedAbilities};
use crate::engine::subscriptions::{Digest, clone_response};
use crate::engine::telemetry::{self, Parent};
use crate::engine::{Engine, Operation, errors_ext};

/// A request without its data, to run again.
#[derive(Clone)]
pub(crate) struct Spec {
    query: String,
    variables: async_graphql::Variables,
    operation: Operation,
    prepared: Prepared,
}

impl Spec {
    pub fn new(request: &async_graphql::Request, operation: Operation, prepared: Prepared) -> Self {
        Self { query: request.query.clone(), variables: request.variables.clone(), operation, prepared }
    }

    /// The request as the client sent it, for traces.
    fn sent(&self) -> async_graphql::Request {
        async_graphql::Request::new(self.query.clone()).variables(self.variables.clone())
    }

    fn key(&self) -> String {
        format!(
            "{}\u{0}{:?}\u{0}{}",
            self.query,
            self.operation.name,
            serde_json::to_string(&self.variables).unwrap_or_default()
        )
    }
}

/// Where a query subscription is between two results. Another execution can
/// take it and go on from there, without running for what is known.
pub(crate) struct Paused {
    /// The changes since the last result.
    pub changes: broadcast::Receiver<Arc<Change>>,

    /// The rows of the last result.
    pub held: Rows,

    /// The last result was that the row doesn't exist. async-graphql ends an
    /// execution at its first error, but this subscription waits for the row.
    pub is_missing: bool,
}

/// A place for one to leave and to take.
pub(crate) type Parked = Arc<Mutex<Option<Paused>>>;

/// Data of a request that may go on with a subscription.
pub(crate) struct Resume {
    /// How many results the subscriber got before this execution.
    pub earlier: usize,
    pub parked: Parked,
}

/// The groups running on this instance. The key of one names its engine, which
/// it keeps alive.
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
    digest: Digest,

    /// An error of the root field ended the group.
    failed: bool,

    /// `None` when host code saw the context: nobody may take it.
    fingerprint: Option<String>,

    /// The abilities the run resolved.
    abilities: UsedAbilities,

    /// See [`Session::as_of`].
    as_of: u64,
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
    received: usize,

    /// Whether to leave out results equal to the one before.
    distinct: bool,

    /// Of the last result.
    last: Option<Digest>,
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

/// A result, and where the subscription goes on.
struct Step {
    response: Response,

    /// The response's, when the group made it for all of its members.
    digest: Option<Digest>,

    state: State,
}

impl Step {
    fn new(response: Response, state: State) -> Self {
        Self { response, digest: None, state }
    }
}

impl Subscriber {
    /// Whether the client had this result last. Remembers it.
    fn is_repeat(&mut self, step: &Step) -> bool {
        if !self.distinct {
            return false;
        }

        let digest = step.digest.unwrap_or_else(|| Digest::of(&step.response));
        self.last.replace(digest) == Some(digest)
    }

    /// Runs alone, after `earlier` results.
    fn alone(&self, earlier: usize, parked: Parked) -> State {
        let resume = Resume { earlier, parked: parked.clone() };
        let request = self.spec.prepared.request().data(self.session.clone()).data(resume);
        State::Alone(Alone { stream: self.engine.schema.execute_stream(request).boxed(), first: true, parked })
    }

    /// The next result.
    async fn step(&self, state: State) -> Option<Step> {
        match state {
            State::Alone(alone) => self.step_alone(alone).await,
            State::Member(member) => self.step_member(member).await,
            State::Done => None,
        }
    }

    async fn step_alone(&self, mut alone: Alone) -> Option<Step> {
        let mut response = alone.stream.next().await?;
        if alone.parked.lock().unwrap().as_ref().is_some_and(|paused| paused.is_missing) {
            return Some(Step::new(response, self.alone(self.received + 1, alone.parked)));
        }

        // an error below the root doesn't end the subscription
        let failed = response.is_err();
        errors_ext::collect(&self.session.errors, &mut response);
        self.spec.prepared.clean(&mut response);
        self.session.answer.check(&mut response, false);

        let first = std::mem::replace(&mut alone.first, false);
        if first
            && !failed
            && let Some(group) = self.engine.join(&self.session, &self.spec, &alone.parked).await
        {
            // unseen: the member gets the group's latest result, unless its own
            // is newer (dropped later if they are equal)
            let results = group.results.clone();
            return Some(Step::new(response, State::Member(Member { _group: group, results })));
        }

        Some(Step::new(response, State::Alone(alone)))
    }

    async fn step_member(&self, mut member: Member) -> Option<Step> {
        let run = loop {
            member.results.changed().await.ok()?;

            // the group may still be about to run for a change that the first
            // result of its new member contains
            let run = member.results.borrow_and_update().clone()?;
            if run.as_of >= self.session.as_of.load(Ordering::SeqCst) || run.failed {
                break run;
            }
        };

        if let Err(e) = self.session.renew().await {
            return Some(Step::new(Response::from_errors(vec![server_error(e)]), State::Done));
        }

        // an error ended the group
        if !self.may_take(&run).await || run.failed {
            // run alone again, and maybe join another group
            drop(member);
            return Box::pin(self.step(self.alone(self.received, Parked::default()))).await;
        }

        self.session.as_of.store(run.as_of, Ordering::SeqCst);
        Some(Step { response: clone_response(&run.response), digest: Some(run.digest), state: State::Member(member) })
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
    prepared: Prepared,

    /// The group's name in [`Groups`].
    key: String,

    /// The abilities members share.
    fingerprint: String,
}

impl GroupRun {
    async fn send_all(self, mut results: BoxStream<'static, Response>) {
        while let Some(mut response) = results.next().await {
            let failed = response.is_err();
            errors_ext::collect(&self.session.errors, &mut response);
            self.prepared.clean(&mut response);
            self.session.answer.check(&mut response, false);
            self.span.in_scope(|| self.engine.finish(&self.session.errors, &self.span, &mut response));
            self.session.errors.lock().unwrap().reset();

            let fingerprint = self.session.fingerprint().await;
            let abilities = self.session.touched().abilities;
            let as_of = self.session.as_of.load(Ordering::SeqCst);
            if fingerprint.as_ref() != Some(&self.fingerprint) || failed {
                // its abilities changed, or the error ends it: no new member may join it,
                // and members leave it with this result
                self.engine.subscriptions.groups.0.lock().unwrap().remove(&self.key);
            }

            let digest = Digest::of(&response);
            let run = Run { response, digest, failed, fingerprint, abilities, as_of };
            if self.sender.send(Some(Arc::new(run))).is_err() {
                break;
            }
        }
    }
}

impl Engine {
    /// A subscription that shares its runs with equal ones where it can. With
    /// `distinct`, results equal to the one before are left out.
    pub(crate) fn multiplexed(
        &self,
        session: Arc<Session>,
        spec: Spec,
        distinct: bool,
    ) -> BoxStream<'static, Response> {
        let subscriber = Subscriber { engine: self.clone(), session, spec, received: 0, distinct, last: None };
        let alone = subscriber.alone(0, Parked::default());

        stream::unfold((subscriber, alone), |(mut subscriber, mut state)| async move {
            loop {
                let step = subscriber.step(state).await?;
                subscriber.received += 1;
                if !subscriber.is_repeat(&step) {
                    return Some((step.response, (subscriber, step.state)));
                }

                state = step.state;
            }
        })
        .boxed()
    }

    /// The group for this session's subscription; `None` when it can't share. A
    /// new group goes on with what the subscription `parked`.
    async fn join(&self, session: &Arc<Session>, spec: &Spec, parked: &Parked) -> Option<Arc<Group>> {
        if !self.subscriptions.multiplex {
            return None;
        }

        let fingerprint = session.fingerprint().await?;
        let leaves_out = session.errors.lock().unwrap().leaves_out;
        // other engines of the instance may have other fields of the same name
        let engine = Arc::as_ptr(&self.shared);
        let key = format!("{engine:p}\u{0}{}\u{0}{leaves_out}\u{0}{fingerprint}", spec.key());
        let mut groups = self.subscriptions.groups.0.lock().unwrap();
        if let Some(group) = groups.get(&key).and_then(Weak::upgrade) {
            return Some(group);
        }

        groups.retain(|_, g| g.strong_count() > 0);
        let paused = parked.lock().unwrap().take()?;

        tracing::debug!(groups = groups.len() + 1, "query subscription group starts");
        let group = self.start_group(session, spec, paused, key.clone(), fingerprint);
        groups.insert(key, Arc::downgrade(&group));
        Some(group)
    }

    fn start_group(
        &self,
        member: &Session,
        spec: &Spec,
        paused: Paused,
        key: String,
        fingerprint: String,
    ) -> Arc<Group> {
        // without a refresh: one member's revoked context can't end the others
        let session = Arc::new(member.to_share());
        // the group's runs report under a `graphql.subscribe` span of its own
        // (transport `shared`), a trace that follows from the member that began
        // it, which may end first
        let span = telemetry::operation_span(
            &self.shared,
            session.transport,
            &spec.sent(),
            Some(&spec.operation),
            Parent::Follows,
        );
        let prepared = spec.prepared.clone();
        let resume = Resume { earlier: 0, parked: Arc::new(Mutex::new(Some(paused))) };
        let request = prepared.request().data(session.clone()).data(resume);
        let results = telemetry::in_span(span.clone(), self.schema.execute_stream(request));

        let (sender, receiver) = watch::channel(None);
        let (stop, registration) = AbortHandle::new_pair();
        let run = GroupRun { engine: self.clone(), session, span, sender, prepared, key, fingerprint };
        self.shared.runtime.spawn(Abortable::new(run.send_all(results), registration).map(drop));
        Arc::new(Group { results: receiver, stop })
    }
}
