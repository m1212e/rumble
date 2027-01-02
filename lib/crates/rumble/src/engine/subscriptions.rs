//! The subscriptions running now: how many, how long, and which of their
//! results clients get.

use std::collections::HashSet;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_graphql::Response;
use futures_util::future::{Either, pending, select};
use futures_util::stream::{self, BoxStream};
use futures_util::{Stream, StreamExt};
use sha2::{Digest as _, Sha256};

use crate::engine::instance::failure;
use crate::engine::{BoxFuture, Engine, multiplex};

/// Running subscriptions, their lifetime and their sharing.
pub(crate) struct Subscriptions {
    /// Ends every subscription after this long; `None` lets them run on.
    pub(crate) max_lifetime: Option<Duration>,

    /// Becomes true when they have to end, see [`Ending`].
    pub(crate) ended: tokio::sync::watch::Sender<bool>,

    /// How many run now on the engines of the instance, counted by
    /// [`RunningGuard`].
    pub(crate) running: Arc<AtomicUsize>,

    /// Whether equal subscriptions share their runs.
    pub(crate) multiplex: bool,

    /// The groups of subscriptions sharing their runs now, of every engine of
    /// the instance.
    pub(crate) groups: Arc<multiplex::Groups>,

    /// The host's own subscription fields, of which every event counts.
    pub(crate) own_fields: HashSet<String>,
}

/// Counts a subscription as running until it is dropped, which happens with the
/// subscription's stream.
pub(crate) struct RunningGuard(Arc<AtomicUsize>);

impl RunningGuard {
    pub(crate) fn new(s: &Arc<Subscriptions>) -> Self {
        s.running.fetch_add(1, Ordering::Relaxed);
        Self(s.running.clone())
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The error a subscription ends with when it reached its lifetime.
pub const SUBSCRIPTION_EXPIRED: &str = "SUBSCRIPTION_EXPIRED";

/// The error a subscription ends with when the tables it reads changed.
pub const SCHEMA_CHANGED: &str = "SCHEMA_CHANGED";

/// Ends the subscriptions of an engine, without keeping the engine.
#[derive(Clone)]
#[cfg(feature = "runtime-schema")]
pub(crate) struct Ending(std::sync::Weak<Subscriptions>);

#[cfg(feature = "runtime-schema")]
impl Ending {
    /// Whether some may still run.
    pub fn is_needed(&self) -> bool {
        self.0.strong_count() > 0
    }

    /// Ends those that run and those that start from now on with
    /// [`SCHEMA_CHANGED`].
    pub fn end(&self) {
        if let Some(subscriptions) = self.0.upgrade() {
            subscriptions.ended.send_replace(true);
        }
    }
}

impl Engine {
    #[cfg(feature = "runtime-schema")]
    pub(crate) fn ending(&self) -> Ending {
        Ending(Arc::downgrade(&self.subscriptions))
    }

    /// Waits until a subscription has to end: for its last response.
    fn end(&self) -> BoxFuture<Response> {
        let lifetime = self.subscriptions.max_lifetime.map(|max| self.shared.runtime.sleep(max));
        let mut ended = self.subscriptions.ended.subscribe();
        Box::pin(async move {
            let expired = async {
                match lifetime {
                    Some(lifetime) => lifetime.await,
                    None => pending().await,
                }
            };

            let changed = async {
                if ended.wait_for(|ended| *ended).await.is_err() {
                    // the engine is gone, and its subscriptions with it
                    pending::<()>().await;
                }
            };

            match select(pin!(expired), pin!(changed)).await {
                Either::Left(_) => {
                    failure("The subscription reached its lifetime; subscribe again.", SUBSCRIPTION_EXPIRED)
                }
                Either::Right(_) => {
                    failure("The tables this subscription reads changed; subscribe again.", SCHEMA_CHANGED)
                }
            }
        })
    }

    /// A subscription counted while it runs, ended after the lifetime.
    pub(crate) fn limited(
        &self,
        stream: impl Stream<Item = Response> + Send + 'static,
    ) -> BoxStream<'static, Response> {
        let guard = RunningGuard::new(&self.subscriptions);
        let end = self.end();

        // counted until the stream ends or is dropped
        stream::unfold(Some((stream.boxed(), end, guard)), |running| async move {
            let (mut stream, mut end, guard) = running?;
            let next = match select(&mut end, stream.next()).await {
                Either::Left((last, _)) => return Some((last, None)),
                Either::Right((next, _)) => next,
            };

            Some((next?, Some((stream, end, guard))))
        })
        .boxed()
    }

    /// Groups of subscriptions sharing their runs now.
    pub fn shared_subscription_groups(&self) -> usize {
        self.subscriptions.groups.len()
    }

    /// Subscriptions running now (query subscriptions and subscription fields, on
    /// every transport), e.g. to watch for leaks.
    pub fn active_subscriptions(&self) -> usize {
        self.subscriptions.running.load(Ordering::Relaxed)
    }
}

/// Tells whether two responses are the same to a client. A subscription keeps
/// this of its last one, which may be long.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Digest([u8; 32]);

impl Digest {
    pub fn of(response: &Response) -> Self {
        // nobody finds two texts with the same SHA-256, so no change gets lost
        let text = serde_json::to_vec(&(&response.data, &response.errors)).expect("responses are JSON");
        Self(Sha256::digest(text).into())
    }
}

pub(crate) fn clone_response(r: &Response) -> Response {
    let mut out = Response::new(r.data.clone());
    out.errors = r.errors.clone();
    out
}
