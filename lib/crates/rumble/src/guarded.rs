//! Typed reads and writes through the caller's abilities.

use std::sync::Arc;

use rumble_core::filter;
use rumble_core::loader::{Assignments, ListArgs, Matches, Update};
use toasty::schema::Model;
use toasty::stmt::{IntoInsert, IntoStatement, List};
use toasty_core::stmt::{Expr, Statement};

use crate::rows::{load_row, load_rows};
use crate::{Action, BoxFuture, Error, Session, statement};

/// Typed reads and writes through the caller's abilities. Each call takes
/// a Toasty query (`Post::all()`, `Post::filter(...)`,
/// `Post::filter_by_author_id(id)`, with `order_by`, `limit` and `offset`).
#[derive(Clone)]
pub struct Guarded {
    session: Arc<Session>,
}

/// The call itself, with the session and the action to check.
type Run<T> = Box<dyn FnOnce(Arc<Session>, String) -> BoxFuture<Result<T, Error>> + Send>;

/// A pending [`Guarded`] call: `.await` it, or change its action first.
///
/// ```ignore
/// let drafts = r.guarded.find_many(Post::all()).action("edit").await?;
/// ```
pub struct GuardedRequest<T> {
    session: Arc<Session>,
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
    fn new<Fut>(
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
    fn then<U>(self, f: impl FnOnce(T) -> Result<U, Error> + Send + 'static) -> GuardedRequest<U> {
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

impl Guarded {
    pub(crate) fn new(session: Arc<Session>) -> Self {
        Self { session }
    }

    /// The rows the caller may `action`, as a filter. Column masks and
    /// application filters are not part of it.
    ///
    /// ```ignore
    /// let mine = Post::filter(r.guarded.filter::<Post>("read").await?).exec(&mut db).await?;
    /// ```
    pub async fn filter<M: Model>(&self, action: impl Action) -> Result<toasty::stmt::Expr<bool>, Error> {
        let filter = self.session.row_filter(M::id(), action.name()).await?;
        Ok(toasty::stmt::Expr::from_untyped(filter))
    }

    /// Reads the rows of a query the caller may read.
    ///
    /// ```ignore
    /// let posts = r.guarded.find_many(Post::filter_by_author_id(id)).await?;
    /// ```
    pub fn find_many<M, Q>(&self, query: Q) -> GuardedRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        let args = page_of::<M>(query);

        GuardedRequest::new(&self.session, "read", move |s, action| async move {
            let rows = s.find_rows(M::id(), args?, &action).await?;
            load_rows(s.meta(), &rows)
        })
    }

    /// Reads the first row of a query the caller may read.
    ///
    /// ```ignore
    /// let post = r.guarded.find_first(Post::filter_by_id(id)).await?;
    /// ```
    pub fn find_first<M, Q>(&self, query: Q) -> GuardedRequest<Option<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        let args = page_of::<M>(query);

        GuardedRequest::new(&self.session, "read", move |s, action| async move {
            let args = ListArgs { limit: Some(1), ..args? };
            let rows = s.find_rows(M::id(), args, &action).await?;
            rows.first().map(|r| load_row::<M>(s.meta(), r)).transpose()
        })
    }

    /// Like [`find_first`](Self::find_first), but fails with `NOT_FOUND`
    /// when the caller can't read a matching row.
    ///
    /// ```ignore
    /// let post = r.guarded.find_first_or_throw(Post::filter_by_id(id)).await?;
    /// ```
    pub fn find_first_or_throw<M, Q>(&self, query: Q) -> GuardedRequest<M>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        self.find_first(query).then(|row| row.ok_or_else(|| not_found::<M>("read")))
    }

    /// Counts the rows of a query the caller may read.
    ///
    /// ```ignore
    /// let n = r.guarded.count(Post::all()).await?;
    /// ```
    pub fn count<M, Q>(&self, query: Q) -> GuardedRequest<u64>
    where
        M: Model,
        Q: IntoStatement<Returning = List<M>>,
    {
        let args = page_of::<M>(query);
        let model = M::id();

        GuardedRequest::new(&self.session, "read", move |s, action| async move {
            s.count(model, args?.filter, Some(&action)).await
        })
    }

    /// Inserts a row the caller may create; returns it as the caller may
    /// read it (`None` when they may not).
    ///
    /// ```ignore
    /// let post = r.guarded.insert(Post::create().content("Hi")).await?;
    /// ```
    pub fn insert<I>(&self, create: I) -> GuardedRequest<Option<I::Model>>
    where
        I: IntoInsert,
        I::Model: Send + 'static,
    {
        self.insert_many([create]).then(|rows| Ok(rows.into_iter().next()))
    }

    /// Inserts rows the caller may create; returns those the caller may read.
    pub fn insert_many<I>(&self, creates: impl IntoIterator<Item = I>) -> GuardedRequest<Vec<I::Model>>
    where
        I: IntoInsert,
        I::Model: Send + 'static,
    {
        let inserts: Vec<Statement> =
            creates.into_iter().map(|c| toasty::Statement::from(c.into_insert()).into_untyped()).collect();

        let model = <I::Model as Model>::id();

        GuardedRequest::new(&self.session, "create", move |s, action| async move {
            let mut rows = Vec::new();
            for insert in inserts {
                rows.extend(statement::insert_rows(s.meta(), model, insert)?);
            }

            let inserted = s.insert_rows(model, rows, &action).await?;
            load_rows(s.meta(), &inserted)
        })
    }

    /// Updates the rows of a query the caller may update; `set` gets the
    /// model's update builder. Returns the rows as the caller may read them.
    ///
    /// ```ignore
    /// let hidden = r.guarded.update(Post::filter_by_author_id(id), |p| p.published(false)).await?;
    /// ```
    pub fn update<M, Q, F>(&self, query: Q, set: F) -> GuardedRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
        F: FnOnce(M::UpdateQuery) -> M::UpdateQuery,
        M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement,
    {
        self.update_matching(page_of::<M>(query), assignments_of::<M, F>(set), Matches::Any)
    }

    /// Like [`update`](Self::update), but fails with `NOT_FOUND` when no
    /// row the caller may update matches.
    ///
    /// ```ignore
    /// let hidden = r.guarded.update_or_throw(Post::filter_by_author_id(id), |p| p.published(false)).await?;
    /// ```
    pub fn update_or_throw<M, Q, F>(&self, query: Q, set: F) -> GuardedRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
        F: FnOnce(M::UpdateQuery) -> M::UpdateQuery,
        M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement,
    {
        self.update(query, set).then(|rows| non_empty(rows, "update"))
    }

    /// Updates the one row of a query and returns it. Changes nothing and
    /// fails with `NOT_FOUND` when no row the caller may update matches, or
    /// with `BAD_REQUEST` when several do.
    ///
    /// ```ignore
    /// let user = r.guarded.update_one(User::filter_by_id(id), |u| u.name("Ada")).await?;
    /// ```
    pub fn update_one<M, Q, F>(&self, query: Q, set: F) -> GuardedRequest<M>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
        F: FnOnce(M::UpdateQuery) -> M::UpdateQuery,
        M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement,
    {
        self.update_matching(page_of::<M>(query), assignments_of::<M, F>(set), Matches::One).then(only_row)
    }

    /// Deletes the one row of a query and returns it as it was. Deletes
    /// nothing and fails with `NOT_FOUND` when no row the caller may delete
    /// matches, or with `BAD_REQUEST` when several do.
    ///
    /// ```ignore
    /// let post = r.guarded.delete_one(Post::filter_by_id(id)).await?;
    /// ```
    pub fn delete_one<M, Q>(&self, query: Q) -> GuardedRequest<M>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        self.delete_matching(page_of::<M>(query), Matches::One).then(only_row)
    }

    /// Like [`delete`](Self::delete), but fails with `NOT_FOUND` when no
    /// row the caller may delete matches.
    pub fn delete_or_throw<M, Q>(&self, query: Q) -> GuardedRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        self.delete(query).then(|rows| non_empty(rows, "delete"))
    }

    /// Deletes the rows of a query the caller may delete; returns them as
    /// the caller could read them before.
    ///
    /// Your foreign keys decide about the rows that refer to them (`ON
    /// DELETE`). Toasty doesn't create foreign keys: add them to a migration.
    /// Without one, rows keep referring to what is gone.
    ///
    /// ```ignore
    /// let deleted = r.guarded.delete(Post::filter_by_author_id(id)).await?;
    /// ```
    pub fn delete<M, Q>(&self, query: Q) -> GuardedRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        self.delete_matching(page_of::<M>(query), Matches::Any)
    }

    /// Updates the rows of a query, as many as `matches` says.
    fn update_matching<M: Model + Send + 'static>(
        &self,
        query: Result<ListArgs, Error>,
        set: Result<Assignments, Error>,
        matches: Matches,
    ) -> GuardedRequest<Vec<M>> {
        GuardedRequest::new(&self.session, "update", move |s, action| async move {
            let update = Update { filter: rows_of(query?), set: set?, defaults: vec![], action: &action, matches };
            let rows = s.update_rows(M::id(), update).await?;
            load_rows(s.meta(), &rows)
        })
    }

    /// Deletes the rows of a query, as many as `matches` says.
    fn delete_matching<M: Model + Send + 'static>(
        &self,
        query: Result<ListArgs, Error>,
        matches: Matches,
    ) -> GuardedRequest<Vec<M>> {
        GuardedRequest::new(&self.session, "delete", move |s, action| async move {
            let rows = s.delete_rows(M::id(), rows_of(query?), &action, matches).await?;
            load_rows(s.meta(), &rows)
        })
    }
}

/// The filter, order and page of a query on `M`.
fn page_of<M: Model>(query: impl IntoStatement<Returning = List<M>>) -> Result<ListArgs, Error> {
    statement::list_args(M::id(), query.into_statement().into_untyped())
}

/// The rows a write concerns, as a filter.
fn rows_of(query: ListArgs) -> Expr {
    query.filter.unwrap_or_else(filter::always)
}

/// The row of a write with [`Matches::One`].
fn only_row<M: Model>(rows: Vec<M>) -> Result<M, Error> {
    rows.into_iter().next().ok_or_else(|| Error::internal("the written row is missing"))
}

/// The columns `set` sets on the model's update builder.
fn assignments_of<M, F>(set: F) -> Result<Assignments, Error>
where
    M: Model,
    F: FnOnce(M::UpdateQuery) -> M::UpdateQuery,
    M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement,
{
    let builder = set(M::UpdateQuery::from(toasty::stmt::Query::<List<M>>::all()));
    statement::assignments(builder.into_statement().into_untyped())
}

/// The `NOT_FOUND` error of the `…_or_throw` calls.
fn not_found<M: Model>(what: &str) -> Error {
    let name = std::any::type_name::<M>().rsplit("::").next().unwrap_or("row");
    Error::not_found(format!("No matching `{name}` row to {what}."))
}

/// `rows`, or `NOT_FOUND` when there are none.
fn non_empty<M: Model>(rows: Vec<M>, what: &str) -> Result<Vec<M>, Error> {
    if rows.is_empty() { Err(not_found::<M>(what)) } else { Ok(rows) }
}
