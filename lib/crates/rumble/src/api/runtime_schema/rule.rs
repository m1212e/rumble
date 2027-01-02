//! The rule of the app, which says what a caller may read of the tables made at
//! runtime: a function that may ask for the app's table of rights.

use std::sync::Arc;

use toasty::Db;

use super::grants::{RuntimeTables, TableGrant};
use super::stored::{RightsTable, Stored};
use crate::api::{BoxFuture, Ctx, Error, context};

type Answer = BoxFuture<Result<Vec<TableGrant>, Error>>;

/// What a rule is asked, with the connection to the table of rights if it has one.
type Ask = dyn Fn(Ctx, RuntimeTables, Option<&Db>) -> Answer + Send + Sync;

/// A rule of any context, and where it has its rights.
#[derive(Clone)]
pub struct AnyRule {
    pub(super) table: Option<RightsTable>,
    ask: Arc<Ask>,
}

impl AnyRule {
    pub(super) async fn ask(&self, ctx: Ctx, tables: RuntimeTables, db: Option<&Db>) -> Result<Vec<TableGrant>, Error> {
        (self.ask)(ctx, tables, db).await
    }
}

/// A function that can be the rule of a [`RuntimeSchema`](super::RuntimeSchema). With a
/// [`Stored`] it reads the app's table of rights. Without, the rights are in the code
/// or in the context.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be the rule of a `RuntimeSchema`",
    note = "it is an `async fn(Arc<Context>, RuntimeTables) -> Result<Vec<TableGrant>, Error>`, or has a \
            `Stored<Right>` as its third argument",
    note = "the arguments of a closure need their types"
)]
pub trait RuntimeRule<Arguments> {
    #[doc(hidden)]
    fn erase(self) -> AnyRule;
}

impl<C, F, Fut> RuntimeRule<(Arc<C>, RuntimeTables)> for F
where
    C: Send + Sync + 'static,
    F: Fn(Arc<C>, RuntimeTables) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<TableGrant>, Error>> + Send + 'static,
{
    fn erase(self) -> AnyRule {
        let ask = move |ctx, tables, _: Option<&Db>| -> Answer {
            match context::downcast::<C>(ctx) {
                Ok(caller) => Box::pin(self(caller, tables)),
                Err(e) => Box::pin(async { Err(e) }),
            }
        };

        AnyRule { table: None, ask: Arc::new(ask) }
    }
}

impl<C, M, F, Fut> RuntimeRule<(Arc<C>, RuntimeTables, Stored<M>)> for F
where
    C: Send + Sync + 'static,
    M: toasty::schema::Model + 'static,
    F: Fn(Arc<C>, RuntimeTables, Stored<M>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<TableGrant>, Error>> + Send + 'static,
{
    fn erase(self) -> AnyRule {
        let ask = move |ctx, tables, db: Option<&Db>| -> Answer {
            let connected = db.ok_or_else(|| Error::internal("the table of rights is not connected"));
            match context::downcast::<C>(ctx).and_then(|caller| Ok((caller, connected?))) {
                Ok((caller, db)) => Box::pin(self(caller, tables, Stored::new(db.clone()))),
                Err(e) => Box::pin(async { Err(e) }),
            }
        };

        AnyRule { table: Some(RightsTable::of::<M>()), ask: Arc::new(ask) }
    }
}
