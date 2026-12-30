//! A pending call of [`Guarded`](super::Guarded).

use std::sync::Arc;

use crate::{Action, BoxFuture, Error, Session};

/// The call itself, with the session and the action to check.
type Run<T> = Box<dyn FnOnce(Arc<Session>, String) -> BoxFuture<Result<T, Error>> + Send>;

/// A pending [`Guarded`](crate::Guarded) call: `.await` it, or change its action first.
///
/// ```ignore
/// let drafts = r.guarded.find_many(Post::all()).action("edit").await?;
/// ```
pub struct GuardedRequest<T> {
    session: Arc<Session>,

    /// What the caller has to be allowed.
    action: String,

    run: Run<T>,
}

impl<T> GuardedRequest<T> {
    /// Checks this action instead of the default (`read`, `create`,
    /// `update` or `delete`).
    pub fn action(mut self, action: impl Action) -> Self {
        self.action = action.name().to_string();
        self
    }
}

impl<T: Send + 'static> GuardedRequest<T> {
    pub(super) fn new<Fut>(
        session: &Arc<Session>,
        action: &str,
        run: impl FnOnce(Arc<Session>, String) -> Fut + Send + 'static,
    ) -> Self
    where
        Fut: Future<Output = Result<T, Error>> + Send + 'static,
    {
        Self { session: session.clone(), action: action.into(), run: Box::new(|s, action| Box::pin(run(s, action))) }
    }

    /// The same call with its answer passed through `f`.
    pub(super) fn then<U>(self, f: impl FnOnce(T) -> Result<U, Error> + Send + 'static) -> GuardedRequest<U> {
        let GuardedRequest { session, action, run } = self;

        GuardedRequest {
            session,
            action,
            run: Box::new(move |s, action| Box::pin(async move { f(run(s, action).await?) })),
        }
    }
}

impl<T: 'static> IntoFuture for GuardedRequest<T> {
    type Output = Result<T, Error>;
    type IntoFuture = BoxFuture<Result<T, Error>>;

    fn into_future(self) -> Self::IntoFuture {
        (self.run)(self.session, self.action)
    }
}
