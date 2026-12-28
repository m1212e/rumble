//! The transactions that run, as far as the code called in them can tell.

use std::sync::{Arc, Mutex};

use crate::{Error, Session};

/// Announces a change.
type Announce = Box<dyn Fn() + Send>;

/// The changes announced in a transaction.
#[derive(Clone, Default)]
pub(crate) struct Announced(Arc<Mutex<Vec<Announce>>>);

impl Announced {
    /// Announces them again.
    pub(crate) fn again(&self) {
        let changes = std::mem::take(&mut *self.0.lock().unwrap());
        changes.iter().for_each(|announce| announce());
    }
}

#[derive(Clone)]
struct Running {
    /// The one of the resolver that opened it, not the one inside.
    session: Arc<Session>,

    announced: Announced,
}

tokio::task_local! {
    static RUNNING: Running;
}

/// Runs `body`, the inside of a transaction of `session`. What it announced has
/// to be announced again after the commit: subscriptions read the old rows
/// before.
pub(crate) async fn inside<T>(session: &Arc<Session>, body: impl Future<Output = T>) -> (T, Announced) {
    let announced = Announced::default();
    let running = Running { session: session.clone(), announced: announced.clone() };
    (RUNNING.scope(running, body).await, announced)
}

/// Announces a change made outside rumble.
pub(crate) fn announce(change: impl Fn() + Send + 'static) {
    change();
    let _ = RUNNING.try_with(|running| running.announced.0.lock().unwrap().push(Box::new(change)));
}

/// Refuses a write or transaction of the resolver's own tools inside of its
/// `transaction`: each waits for a connection that the other holds.
pub(crate) fn refuse_inside(session: &Arc<Session>, call: &str) -> Result<(), Error> {
    match RUNNING.try_with(|running| Arc::ptr_eq(&running.session, session)) {
        Ok(true) => Err(Error::new(format!(
            "`{call}` of the resolver can't run inside of its `transaction`. Use the one of `tx`, or call it after \
             the transaction."
        ))),
        _ => Ok(()),
    }
}
