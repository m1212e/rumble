//! The subscriptions running now: how many, how long, and which of their
//! results clients get.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_graphql::Response;
use futures_util::future::{Either, select};
use futures_util::stream::{self, BoxStream};
use futures_util::{Stream, StreamExt};
use sha2::{Digest as _, Sha256};

use crate::engine::instance::failure;
use crate::engine::{Engine, multiplex};

/// Running subscriptions, their lifetime and their sharing.
pub(crate) struct Subscriptions {
    /// Ends every subscription after this long; `None` lets them run on.
    pub(crate) max_lifetime: Option<Duration>,

    /// How many run now, counted by [`RunningGuard`].
    pub(crate) running: AtomicUsize,

    /// Whether equal subscriptions share their runs.
    pub(crate) multiplex: bool,

    /// The groups of subscriptions sharing their runs now.
    pub(crate) groups: multiplex::Groups,

    /// The host's own subscription fields, of which every event counts.
    pub(crate) own_fields: HashSet<String>,
}

/// Counts a subscription as running until it is dropped, which happens with the
/// subscription's stream.
pub(crate) struct RunningGuard(Arc<Subscriptions>);

impl RunningGuard {
    pub(crate) fn new(s: &Arc<Subscriptions>) -> Self {
        s.running.fetch_add(1, Ordering::Relaxed);
        Self(s.clone())
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The error a subscription ends with when it reached its lifetime.
pub const SUBSCRIPTION_EXPIRED: &str = "SUBSCRIPTION_EXPIRED";

impl Engine {
    /// A subscription counted while it runs, ended after the lifetime.
    pub(crate) fn limited(
        &self,
        stream: impl Stream<Item = Response> + Send + 'static,
    ) -> BoxStream<'static, Response> {
        let guard = RunningGuard::new(&self.subscriptions);
        let lifetime = self.subscriptions.max_lifetime.map(|max| self.shared.runtime.sleep(max));

        // counted until the stream ends or is dropped
        stream::unfold(Some((stream.boxed(), lifetime, guard)), |running| async move {
            let (mut stream, mut lifetime, guard) = running?;
            let next = match &mut lifetime {
                Some(lifetime) => match select(stream.next(), lifetime).await {
                    Either::Left((next, _)) => next,
                    Either::Right(_) => {
                        let message = "The subscription reached its lifetime; subscribe again.";
                        return Some((failure(message, SUBSCRIPTION_EXPIRED), None));
                    }
                },
                None => stream.next().await,
            };

            Some((next?, Some((stream, lifetime, guard))))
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
