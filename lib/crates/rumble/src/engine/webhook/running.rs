//! The webhook subscriptions of this instance.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_graphql::Response;
use futures_util::future::pending;
use futures_util::stream::BoxStream;
use tokio::sync::{Notify, oneshot};

use super::delivery::Target;
use super::message::End;
use super::queue::Keep;
use crate::engine::Runtime;
use crate::engine::http::HttpResponse;

/// How long a shutdown waits for the targets to take their last message.
const SHUTDOWN: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
pub(crate) struct Hooks(Arc<Running>);

#[derive(Default)]
struct Running {
    hooks: Mutex<HookList>,

    /// Tells that the last one is gone.
    empty: Notify,
}

#[derive(Default)]
struct HookList {
    /// Ends the subscription of an id; `None` once it ends and its target is
    /// still to be told.
    by_id: HashMap<String, Option<oneshot::Sender<End>>>,

    /// The instance shuts down and takes no more.
    closed: bool,
}

/// A subscription and where its results go.
pub(super) struct Subscription {
    pub target: Target,
    pub events: BoxStream<'static, Response>,
    pub keep: Keep,
}

impl Hooks {
    /// Runs what `subscribe` starts for `target`, unless too many run already.
    pub(super) fn start(
        &self,
        target: Target,
        subscribe: impl FnOnce() -> BoxStream<'static, Response>,
        keep: Keep,
    ) -> Result<(), HttpResponse> {
        let ended = self.add(&target)?;
        let subscription = Subscription { target, events: subscribe(), keep };
        let runtime = subscription.target.runtime.clone();
        runtime.spawn(self.clone().run(subscription, ended));
        Ok(())
    }

    fn add(&self, target: &Target) -> Result<oneshot::Receiver<End>, HttpResponse> {
        let mut hooks = self.0.hooks.lock().unwrap();
        if hooks.closed {
            return Err(HttpResponse::error(503, "the server shuts down"));
        }

        if target.config.max_active.is_some_and(|max| hooks.by_id.len() >= max) {
            return Err(HttpResponse::error(429, "too many webhook subscriptions are running"));
        }

        let (end, ended) = oneshot::channel();
        hooks.by_id.insert(target.id.clone(), Some(end));
        Ok(ended)
    }

    async fn run(self, Subscription { target, events, keep }: Subscription, ended: oneshot::Receiver<End>) {
        let lifetime = async {
            match target.config.max_lifetime {
                Some(lifetime) => target.runtime.sleep(lifetime).await,
                None => pending().await,
            }
        };

        let end = tokio::select! {
            Ok(end) = ended => end,
            end = target.deliver(events, keep) => end,
            () = lifetime => End::Lifetime,
        };

        target.complete(end).await;
        self.remove(&target.id);
    }

    fn remove(&self, id: &str) {
        let hooks = &mut self.0.hooks.lock().unwrap().by_id;
        hooks.remove(id);
        if hooks.is_empty() {
            self.0.empty.notify_waiters();
        }
    }

    /// Stops a subscription; whether it runs here.
    pub(crate) fn stop(&self, id: &str) -> bool {
        let mut hooks = self.0.hooks.lock().unwrap();
        let Some(end) = hooks.by_id.get_mut(id) else { return false };
        if let Some(end) = end.take() {
            let _ = end.send(End::Stopped);
        }

        true
    }

    /// Ends every subscription and waits until their targets know, though not
    /// for long.
    pub(super) async fn close(&self, runtime: &Runtime) {
        let empty = self.0.empty.notified();
        {
            let mut hooks = self.0.hooks.lock().unwrap();
            hooks.closed = true;
            if hooks.by_id.is_empty() {
                return;
            }

            for end in hooks.by_id.values_mut().filter_map(Option::take) {
                let _ = end.send(End::Shutdown);
            }
        }

        tokio::select! {
            () = empty => {}
            () = runtime.sleep(SHUTDOWN) => {}
        }
    }
}
