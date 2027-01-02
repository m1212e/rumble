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
//!
//! An [`entity`] is data that is in no table: the app describes those that a request
//! names, and reads them itself. They are in the same small API.

mod build;
mod condition;
mod describe;
mod directory;
mod entity;
mod entity_types;
mod grants;
mod hide;
mod lookup;
mod names;
mod outline;
mod pool;
mod read;
mod rights;
mod rule;
mod runtime;
mod slices;
mod stored;
mod table;
mod tags;
mod taken;
mod watch;

use std::sync::Arc;
use std::time::Duration;

use crate::api::{Error, Raw, Resolve};

pub use self::condition::{Condition, ConditionField, field};
use self::entity::Entities;
pub use self::entity::{Entity, EntityNames, EntityOrder, EntityQuery};
pub use self::grants::{RuntimeTables, TableGrant};
#[cfg(all(feature = "runtime-schema", feature = "tower"))]
pub(crate) use self::names::in_http;
pub(crate) use self::names::{Names, in_operation};
pub(crate) use self::pool::Pooled;
use self::rule::AnyRule;
pub use self::rule::RuntimeRule;
pub(crate) use self::runtime::Runtime;
pub use self::runtime::SchemaRefresh;
pub use self::stored::Stored;
pub(crate) use self::watch::watch;

/// The Postgres schema whose tables the API has besides its models, for
/// [`Setup::runtime_schema`](crate::Setup::runtime_schema). Clients can read them.
///
/// ```ignore
/// let reports = RuntimeSchema::new("reports", |me: Arc<Me>, tables: RuntimeTables| async move {
///     Ok(tables.names().iter().filter(|name| me.reports.contains(name)).map(TableGrant::read).collect())
/// });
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
    rule: AnyRule,
    entities: Option<Entities>,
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
    ///
    /// Rights that people manage are in a table of the app. With a [`Stored`] as its third
    /// argument, the rule reads them from there. rumble doesn't start when this
    /// table is in the runtime schema itself, or when the API shows it and one of its
    /// abilities has no `when`.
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
    /// async fn rights(me: Arc<Me>, tables: RuntimeTables, stored: Stored<Right>) -> Result<Vec<TableGrant>, Error> {
    ///     let of_tables = Right::fields().table_name().in_list(tables.names().to_vec());
    ///     let own = stored.filter(of_tables.and(Right::fields().user_id().eq(me.user_id))).await?;
    ///     Ok(own.into_iter().map(Right::grant).collect())
    /// }
    ///
    /// RuntimeSchema::new("reports", rights)
    /// ```
    ///
    /// `toasty::Json` needs the feature `serde` of Toasty. The model needn't be among those
    /// of the app.
    ///
    /// What rumble can't see is a rule that has rights from elsewhere, and your own
    /// resolvers: one that lets people write rights has to check that they may.
    pub fn new<Arguments>(name: impl Into<String>, rule: impl RuntimeRule<Arguments>) -> Self {
        Self { name: name.into(), rule: rule.erase(), entities: None, every: Some(Duration::from_secs(60)), keep: 200 }
    }

    /// Data that is in no table of this database, next to the tables: clients query it
    /// in the same way, and your app reads it from wherever it is.
    ///
    /// `describe` says what the entities look like that a request names, and may be asked
    /// again for those that their relations lead to. It is asked at every request, so there
    /// can be any number of them and a change counts at once. Return only what the caller
    /// may see: an entity or a field that is missing does not exist for them. As one request
    /// can have it asked ten times, keep what it needs at hand.
    ///
    /// `load` reads the rows, or counts them. The filter, the order and the limit are for
    /// it to apply, and so are rights on rows. Each row is an object with the fields of
    /// [`Resolve::selection`].
    ///
    /// ```ignore
    /// async fn describe(me: Arc<Me>, asked: EntityNames) -> Result<Vec<Entity>, Error> {
    ///     let flight = Entity::new("Flight").field("number", "String").field("seats", "Int");
    ///     Ok(if me.is_pilot && asked.has("Flight") { vec![flight] } else { vec![] })
    /// }
    ///
    /// async fn load(r: Resolve<Me, EntityQuery>) -> Result<Raw, Error> {
    ///     Ok(Raw(r.context.flights.search(&r.args, &r.selection).await?))
    /// }
    ///
    /// // { flight(where: { seats: { gt: 200 } }, limit: 10) { number } flightCount }
    /// RuntimeSchema::new("reports", rights).entities(describe, load)
    /// ```
    ///
    /// A query of the app or a table that the caller may read comes before an entity of the
    /// same name. Entities have no subscriptions, as rumble doesn't learn of changes, and
    /// `runtimeTables` doesn't find them: clients learn of them from a query of your own.
    pub fn entities<C, D, Described, L, Loaded>(mut self, describe: D, load: L) -> Self
    where
        C: Send + Sync + 'static,
        D: Fn(Arc<C>, EntityNames) -> Described + Send + Sync + 'static,
        Described: Future<Output = Result<Vec<Entity>, Error>> + Send + 'static,
        L: Fn(Resolve<C, EntityQuery>) -> Loaded + Send + Sync + 'static,
        Loaded: Future<Output = Result<Raw, Error>> + Send + 'static,
    {
        self.entities = Some(Entities::new(describe, load));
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
