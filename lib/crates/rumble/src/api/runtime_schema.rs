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
mod directory;
mod grants;
mod hide;
mod lookup;
mod outline;
mod pool;
mod read;
mod rights;
mod runtime;
mod slices;
mod table;
mod tags;
mod taken;
mod watch;
mod words;

use std::sync::Arc;
use std::time::Duration;

use self::grants::Rules;
pub use self::grants::{RuntimeTables, TableGrant};
pub(crate) use self::pool::Pooled;
pub use self::runtime::SchemaRefresh;
pub(crate) use self::runtime::{Configure, Runtime};
pub(crate) use self::watch::watch;
#[cfg(all(feature = "runtime-schema", feature = "tower"))]
pub(crate) use self::words::in_http;
pub(crate) use self::words::{Words, in_operation};
use crate::api::{Error, context};

/// The Postgres schema whose tables the API has besides its models, for
/// [`Setup::runtime_schema`](crate::Setup::runtime_schema). Clients can read them.
///
/// A table needs a primary key and a name that GraphQL can have; others are left
/// out with a warning. `sales_q1` has the queries `salesQ1`, `salesQ1ByKey` and
/// `salesQ1Count`. As there may be very many, the schema that clients load has none
/// of them, unless they ask for some: `/graphql?tables=salesQ1,regions`. With
/// `runtimeTables`, `describeRuntimeTables` and `readRuntimeTable` they find and
/// read the ones they may.
///
/// With tens of thousands of tables, two things in Postgres need care:
///
/// - `pg_dump` locks every table, so it needs a higher `max_locks_per_transaction`
///   (4096 is enough for 100,000).
/// - To delete a row, Postgres looks into every table with a foreign key to it. With
///   10,000 of them that takes seconds, see [`comments`](Self::comments) for
///   references without one.
#[derive(Clone)]
pub struct RuntimeSchema {
    name: String,
    every: Option<Duration>,
    listen: Option<String>,
    comments: bool,
    rules: Option<Rules>,
    keep: usize,
}

impl RuntimeSchema {
    /// The tables of the Postgres schema `name`. It is looked at every minute.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            every: Some(Duration::from_secs(60)),
            listen: None,
            comments: false,
            rules: None,
            keep: 200,
        }
    }

    /// Looks for changes this often, or only on
    /// [`Rumble::refresh_schema`](crate::Rumble::refresh_schema) and notifications
    /// with `None`. A look at 50,000 tables keeps Postgres busy for two or three
    /// seconds, one at a single table for a few milliseconds.
    pub fn every(mut self, every: impl Into<Option<Duration>>) -> Self {
        self.every = every.into();
        self
    }

    /// Listens on `url` for `NOTIFY rumble_schema, 'a_table'`, which an app sends
    /// in the transaction that changes the table. Without a name, all are looked
    /// at.
    pub fn listen(mut self, url: impl Into<String>) -> Self {
        self.listen = Some(url.into());
        self
    }

    /// Reads names and references from the comments in the database:
    ///
    /// ```sql
    /// comment on table reports.t2 is '@name sales';
    /// comment on column reports.t2.f3 is '@name title';
    /// comment on column reports.t2.f7 is '@name region @references reports.t5';
    /// ```
    ///
    /// The last one makes a field `region` with the row and a `regionId` with the
    /// value, and leads back from the region as a foreign key does. Postgres
    /// doesn't check it, so that deleting a region stays quick however many tables
    /// reference it.
    ///
    /// Grants name a column as the API does, so whoever may comment on a table can
    /// move them to another column of it. Postgres lets only its owner do so.
    pub fn comments(mut self) -> Self {
        self.comments = true;
        self
    }

    /// How many of the small APIs are kept, each for the tables that some request
    /// needed together (default 200).
    pub fn keep(mut self, most: usize) -> Self {
        self.keep = most.max(1);
        self
    }

    /// Answers what a caller may read, at every request and for every result of a
    /// subscription. It is asked for all the tables that a request may mean at
    /// once, and has to answer them with one query: a search asks for a thousand at
    /// a time. A table without a grant does not exist for the caller, one that nobody
    /// asked about is ignored. An error fails the request and tells its caller that
    /// some table they named exists, so answer without grants if they may read none.
    pub fn rules<C, F, Fut>(mut self, rules: F) -> Self
    where
        C: Send + Sync + 'static,
        F: Fn(Arc<C>, RuntimeTables) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<TableGrant>, Error>> + Send + 'static,
    {
        let rules = Arc::new(rules);
        self.rules = Some(Arc::new(move |ctx, tables| {
            let rules = rules.clone();
            Box::pin(async move { rules(context::downcast::<C>(ctx)?, tables).await })
        }));

        self
    }
}
