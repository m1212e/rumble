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

use futures_util::StreamExt;
use futures_util::future::AbortHandle;
use futures_util::stream::{self, BoxStream};
use tokio::sync::watch;

use crate::session::Session;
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

enum State {
    /// Running alone until its first result tells whether it may share.
    Alone {
        stream: BoxStream<'static, Response>,
        first: bool,
        parked: Parked,
    },

    Member {
        group: Arc<Group>,
        results: watch::Receiver<Option<Arc<Run>>>,
    },
    Done,
}

impl Engine {
    /// A subscription that shares its runs with equal ones where it can.
    pub(crate) fn shared(&self, session: Arc<Session>, spec: Spec) -> BoxStream<'static, Response> {
        let this = self.clone();
        let alone = self.alone(&session, &spec, 0, Parked::default());

        stream::unfold((alone, 0), move |(state, events)| {
            let (this, session, spec) = (this.clone(), session.clone(), spec.clone());

            async move {
                let (response, state) = this.step(state, events, &session, &spec).await?;
                Some((response, (state, events + 1)))
            }
        })
        .boxed()
    }

    fn alone(&self, session: &Arc<Session>, spec: &Spec, earlier: usize, parked: Parked) -> State {
        let resume = Resume { earlier, parked: parked.clone() };
        let stream = self.schema.execute_stream(spec.request().data(session.clone()).data(resume)).boxed();
        State::Alone { stream, first: true, parked }
    }

    /// The next result, after `events` earlier ones.
    async fn step(
        &self,
        state: State,
        events: usize,
        session: &Arc<Session>,
        spec: &Spec,
    ) -> Option<(Response, State)> {
        match state {
            State::Done => None,
            State::Alone { mut stream, first, parked } => {
                let response = stream.next().await?;
                if parked.lock().unwrap().is_some() {
                    return Some((response, self.alone(session, spec, events + 1, parked)));
                }

                if !first || response.is_err() {
                    return Some((response, State::Alone { stream, first: false, parked }));
                }

                let next = match self.join(session, spec).await {
                    Some(group) => {
                        // unseen: the member gets the group's latest result
                        // (dropped later if it equals its own)
                        let results = group.results.clone();
                        State::Member { group, results }
                    }
                    None => State::Alone { stream, first: false, parked },
                };

                Some((response, next))
            }
            State::Member { group, mut results } => {
                results.changed().await.ok()?;

                let run = results.borrow_and_update().clone()?;
                if let Err(e) = session.renew().await {
                    let error = async_graphql::ServerError::new(e.message().to_owned(), None);
                    return Some((Response::from_errors(vec![error]), State::Done));
                }

                // the result must have run under the abilities this member
                // has now: neither the member's nor the group's may have
                // changed since it joined
                let current = match (session.touched().context_dependent, &run.fingerprint) {
                    (false, Some(_)) => session.fingerprint_of(&run.abilities).await,
                    _ => None,
                };

                // an error ended the group
                if current.is_none() || current != run.fingerprint || run.response.is_err() {
                    // run alone again, and maybe join another group
                    drop(group);

                    let alone = self.alone(session, spec, events, Parked::default());
                    return Box::pin(self.step(alone, events, session, spec)).await;
                }

                Some((clone_response(&run.response), State::Member { group, results }))
            }
        }
    }

    /// The group for this session's subscription, started if needed;
    /// `None` when it can't share or nothing can run a group here.
    async fn join(&self, session: &Arc<Session>, spec: &Spec) -> Option<Arc<Group>> {
        let spawn = self.subscriptions.spawn.clone()?;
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

        // the group's own session: the same context and abilities, but no
        // refresh, so one member's revoked context can't end the others
        // an AI member (over MCP, say) shares runs with AI callers only
        let runner = Arc::new(Session::new(self.inner.clone(), session.ctx(), "shared", None).with_ai(session.is_ai()));
        let checker = runner.clone();
        let trace = runner.errors.clone();
        // the group's runs report under a `graphql.subscribe` span of its own
        // (transport `shared`), a trace that follows from the member that began
        // it, which may end first
        let span = self.operation_span(&runner, &spec.request(), true, true);
        tracing::debug!(groups = groups.len() + 1, "query subscription group starts");

        let mut results =
            crate::telemetry::in_span(span.clone(), self.schema.execute_stream(spec.request().data(runner)));

        let (tx, rx) = watch::channel(None);
        let (stop, registration) = AbortHandle::new_pair();
        let this = self.clone();
        let group_key = key.clone();
        let task = futures_util::future::Abortable::new(
            async move {
                while let Some(mut response) = results.next().await {
                    span.in_scope(|| this.finish(&trace, &span, &mut response));
                    *trace.lock().unwrap() = Default::default();

                    let ran_under = checker.fingerprint().await;
                    let abilities = checker.touched().abilities;
                    if ran_under.as_deref() != Some(fingerprint.as_str()) || response.is_err() {
                        // its abilities changed, or the error ends it: no new member may join it,
                        // and members leave it with this result
                        this.subscriptions.groups.0.lock().unwrap().remove(&group_key);
                    }

                    if tx.send(Some(Arc::new(Run { response, fingerprint: ran_under, abilities }))).is_err() {
                        break;
                    }
                }
            },
            registration,
        );

        spawn(Box::pin(async move {
            let _ = task.await;
        }));

        let group = Arc::new(Group { results: rx, stop });
        groups.insert(key, Arc::downgrade(&group));
        Some(group)
    }
}
