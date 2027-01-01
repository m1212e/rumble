//! Tables that come and go while the app runs (feature `runtime-schema`), read
//! from a Postgres schema.
//!
//! The derived models stay as they are, and the API for them is built once. The
//! tables of one Postgres schema come on top, of which there may be a hundred
//! thousand: too many for one API. So rumble only keeps a [`directory`] of them,
//! and answers a request that names some with a small API of the models and
//! these tables, one of the [`slices`]. Who may read them is data as well: one
//! rule answers for all of them, at every request and before its API is chosen.
//! A table without a grant is not in it, and so does not exist for the caller.

mod build;
mod condition;
mod directory;
mod grants;
mod hide;
mod lookup;
mod names;
mod outline;
mod pool;
mod read;
mod rights;
mod runtime;
mod slices;
mod stored;
mod table;
mod tags;
mod taken;
mod watch;

use std::sync::Arc;
use std::time::Duration;

pub use self::condition::{Condition, ConditionField, field};
use self::grants::Rule;
pub use self::grants::{RuntimeTables, TableGrant};
#[cfg(all(feature = "runtime-schema", feature = "tower"))]
pub(crate) use self::names::in_http;
pub(crate) use self::names::{Names, in_operation};
pub(crate) use self::pool::Pooled;
pub(crate) use self::runtime::Runtime;
pub use self::runtime::SchemaRefresh;
use self::stored::Stored;
pub(crate) use self::watch::watch;
use crate::api::{Error, context};

/// The Postgres schema whose tables the API has besides its models, for
/// [`Setup::runtime_schema`](crate::Setup::runtime_schema). Clients can read them.
///
/// ```ignore
/// let reports = RuntimeSchema::new("reports", |me: Arc<Me>, tables: RuntimeTables| async move {
///     Ok(tables.names().iter().filter(|name| me.reports.contains(name)).map(TableGrant::read).collect())
/// })
/// .rights_in_code();
///
/// let r = rumble::rumble().models(models).driver(driver).runtime_schema(reports).connect().await?;
///
/// // after a table was created or changed
/// r.refresh_tables(["sales_q1"]).await?;
/// ```
///
/// A table needs a primary key and a name that GraphQL can have; others are left
/// out with a warning. `sales_q1` has the queries `salesQ1`, `salesQ1ByKey` and
/// `salesQ1Count`. As there may be very many, the schema that clients load has none
/// of them, unless they ask for some: `/graphql?tables=salesQ1,regions`. With
/// `runtimeTables`, `describeRuntimeTables` and `readRuntimeTable` they find and
/// read the ones they may.
///
/// Comments in the database can give other names, and references without a foreign
/// key:
///
/// ```sql
/// comment on table reports.t2 is '@name sales';
/// comment on column reports.t2.f3 is '@name title';
/// comment on column reports.t2.f7 is '@name region @references reports.t5';
/// ```
///
/// The last one makes a field `region` with the row and a `regionId` with the
/// value, and leads back from the region as a foreign key does. Postgres doesn't
/// check it. Grants don't know these names, see [`TableGrant`].
///
/// What a request needs is built when it is first asked for. A caller who may read
/// many tables and always asks for other ones takes the place of what others use, so
/// limit how many requests one may send, as for any API.
///
/// With tens of thousands of tables, two things in Postgres need care:
///
/// - `pg_dump` locks every table, so it needs a higher `max_locks_per_transaction`
///   (4096 is enough for 100,000).
/// - To delete a row, Postgres looks into every table with a foreign key to it. With
///   10,000 of them that takes seconds, and no time with `@references`.
#[derive(Clone)]
pub struct RuntimeSchema {
    name: String,
    rule: Rule,
    stored: Stored,
    every: Option<Duration>,
    keep: usize,
}

impl RuntimeSchema {
    /// The tables of the Postgres schema `name`, and the `rule` that answers what a
    /// caller may read of them.
    ///
    /// The rule is asked at every request and for every result of a subscription, for
    /// all the tables that it may mean at once. Answer with one query: a search asks
    /// for a thousand at a time. A table without a grant does not exist for the
    /// caller, one that nobody asked about is ignored. An error fails the request and
    /// tells its caller that some table they named exists, so answer without grants if
    /// they may read none.
    pub fn new<C, F, Fut>(name: impl Into<String>, rule: F) -> Self
    where
        C: Send + Sync + 'static,
        F: Fn(Arc<C>, RuntimeTables) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<TableGrant>, Error>> + Send + 'static,
    {
        let rule = Arc::new(rule);
        let rule: Rule = Arc::new(move |ctx, tables| {
            let rule = rule.clone();
            Box::pin(async move { rule(context::downcast::<C>(ctx)?, tables).await })
        });

        Self { name: name.into(), rule, stored: Stored::default(), every: Some(Duration::from_secs(60)), keep: 200 }
    }

    /// The model of a table that has the rights, one call for each. rumble doesn't
    /// start when the API shows it or when it is in the runtime schema itself.
    ///
    /// ```ignore
    /// #[derive(toasty::Model)]
    /// struct Right {
    ///     #[key]
    ///     #[auto]
    ///     id: i32,
    ///     user_id: i32,
    ///     table_name: String,
    ///
    ///     #[column(type = jsonb)]
    ///     columns: Option<toasty::Json<Vec<String>>>,
    ///
    ///     // what is no condition can neither be stored nor read
    ///     #[column(type = jsonb)]
    ///     rows: Option<toasty::Json<Condition>>,
    /// }
    ///
    /// RuntimeSchema::new("reports", rule).rights_in::<Right>()
    /// ```
    ///
    /// `toasty::Json` needs the feature `serde` of Toasty.
    ///
    /// It can't see into your own resolvers: one that lets people write rights has to
    /// check that they may.
    pub fn rights_in<M: toasty::schema::Model>(mut self) -> Self {
        self.stored.add::<M>();
        self
    }

    /// Instead of [`rights_in`](Self::rights_in) when no table has them, as the rule
    /// decides by what is in the code or in the session of the caller.
    pub fn rights_in_code(mut self) -> Self {
        self.stored.in_code();
        self
    }

    /// How often it looks for changes that nobody told of with
    /// [`Rumble::refresh_tables`](crate::Rumble::refresh_tables) (default: every
    /// minute), or never with `None`. A look at 50,000 tables keeps Postgres busy for
    /// about three seconds.
    pub fn every(mut self, every: impl Into<Option<Duration>>) -> Self {
        self.every = every.into();
        self
    }

    /// How many of the small APIs are kept, each for the tables that some request
    /// needed together (default 200). One takes one to two MB in an app with 50 models.
    /// Keep more when people often ask for more different tables than that.
    pub fn keep(mut self, most: usize) -> Self {
        self.keep = most.max(1);
        self
    }
}
