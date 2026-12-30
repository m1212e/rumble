//! What the engine needs from the async runtime it runs on: background tasks
//! and timers. Hosts bring their own, as tokio's timers don't work everywhere.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::oneshot;

use crate::engine::BoxFuture;

/// Runs a future in the background.
pub type Spawn = Arc<dyn Fn(BoxFuture<()>) + Send + Sync>;

/// Resolves after a time.
pub type Sleep = Arc<dyn Fn(Duration) -> BoxFuture<()> + Send + Sync>;

/// Resolves once other work that is ready had its turn.
pub type Turn = Arc<dyn Fn() -> BoxFuture<()> + Send + Sync>;

#[derive(Clone)]
pub struct Runtime {
    pub spawn: Spawn,
    pub sleep: Sleep,

    /// Yields to the other tasks of tokio unless the host has work elsewhere.
    pub turn: Turn,
}

impl Runtime {
    pub fn new(
        spawn: impl Fn(BoxFuture<()>) + Send + Sync + 'static,
        sleep: impl Fn(Duration) -> BoxFuture<()> + Send + Sync + 'static,
    ) -> Self {
        Self { spawn: Arc::new(spawn), sleep: Arc::new(sleep), turn: Arc::new(|| Box::pin(tokio::task::yield_now())) }
    }

    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        (self.spawn)(Box::pin(task));
    }

    /// Runs `task` to its end, also if nobody waits for its result any more.
    pub(crate) fn run_detached<T: Send + 'static>(
        &self,
        task: impl Future<Output = T> + Send + 'static,
    ) -> oneshot::Receiver<T> {
        let (done, result) = oneshot::channel();
        self.spawn(async move {
            let _ = done.send(task.await);
        });

        result
    }

    pub(crate) fn turn(&self) -> BoxFuture<()> {
        (self.turn)()
    }

    pub(crate) fn sleep(&self, time: Duration) -> BoxFuture<()> {
        (self.sleep)(time)
    }
}
