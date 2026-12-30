//! What the tests of the engine share.

use rumble::engine::{Grant, Runtime};

/// Tasks and timers on the test's tokio runtime.
pub fn runtime() -> Runtime {
    Runtime::new(|task| drop(tokio::spawn(task)), |time| Box::pin(tokio::time::sleep(time)))
}

/// `grant` with these columns only.
#[allow(dead_code)]
pub fn columns(grant: Grant, names: &[&str]) -> Grant {
    Grant { columns: Some(names.iter().map(|n| n.to_string()).collect()), ..grant }
}
