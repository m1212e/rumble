//! What the tests of the engine share.

use rumble_core::Runtime;

/// Tasks and timers on the test's tokio runtime.
pub fn runtime() -> Runtime {
    Runtime::new(|task| drop(tokio::spawn(task)), |time| Box::pin(tokio::time::sleep(time)))
}
