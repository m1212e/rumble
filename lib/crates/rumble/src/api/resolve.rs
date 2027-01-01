//! What resolvers get.

use std::sync::Arc;

use crate::api::{Error, Guarded, Selection, Session, running};

/// What a resolver gets.
///
/// ```ignore
/// r.query_field("mine").resolve(|r: Resolve<Me>| async move {
///     r.guarded.find_many(Post::filter_by_author_id(r.context.user_id)).await
/// });
/// ```
pub struct Resolve<C, A = (), P = ()> {
    /// The request context.
    pub context: Arc<C>,

    /// The arguments.
    pub args: A,

    /// The row of the object the field is on (`()` on queries and mutations).
    pub parent: P,

    /// The fields the client wants of the result, so that a resolver can leave out
    /// work for the others.
    ///
    /// ```ignore
    /// let with_maker = r.selection.of("aircraft").has("maker");
    /// ```
    pub selection: Selection,

    /// Typed reads and writes, guarded by the caller's abilities.
    pub guarded: Guarded,

    /// The engine's request, the low-level way to read and write.
    pub session: Arc<Session>,
}

impl<C: Send + Sync + 'static, A, P> Resolve<C, A, P> {
    /// What it is for a request with these `args` and this `parent`.
    pub(crate) fn new(context: Arc<C>, args: A, parent: P, selection: Selection, session: Arc<Session>) -> Self {
        Self { context, args, parent, selection, guarded: Guarded::new(session.clone()), session }
    }

    /// Whether an AI agent is calling: over MCP, or because
    /// [`Setup::is_ai`](crate::Setup::is_ai) says so.
    ///
    /// ```ignore
    /// if r.is_ai() {
    ///     return Err(Error::forbidden("Ask a person to do this."));
    /// }
    /// ```
    pub fn is_ai(&self) -> bool {
        self.session.is_ai()
    }

    /// Runs `f` in a transaction: rumble's reads and writes through `tx.guarded`
    /// and your own Toasty queries on `tx.toasty` share it. An `Err` rolls
    /// back, `Ok` commits.
    ///
    /// ```ignore
    /// r.transaction(|tx| async move {
    ///     tx.guarded.delete(Post::filter_by_author_id(tx.context.user_id)).await
    /// })
    /// .await
    /// ```
    pub async fn transaction<T, F, Fut>(&self, f: F) -> Result<T, Error>
    where
        F: FnOnce(Tx<C>) -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        running::refuse_inside(&self.session, "transaction")?;
        let tx = self.session.begin().await?;
        let toasty = tx.db().await?;
        let tools = Tx { context: self.context.clone(), guarded: Guarded::new(tx.session().clone()), toasty };

        let (result, announced) = running::inside(&self.session, f(tools)).await;
        match result {
            Ok(value) => {
                tx.commit().await?;
                announced.again();
                Ok(value)
            }
            Err(e) => {
                if let Err(rollback) = tx.rollback().await {
                    tracing::error!(error = %rollback, "rolling back a transaction failed");
                }

                Err(e)
            }
        }
    }
}

/// What [`Resolve::transaction`] hands its function.
pub struct Tx<C> {
    /// The request context.
    pub context: Arc<C>,

    /// Typed reads and writes, guarded by the caller's abilities.
    pub guarded: Guarded,

    /// Toasty in the transaction, for your own queries: it checks no abilities.
    pub toasty: toasty::Db,
}
