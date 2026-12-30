//! Typed reads and writes through the caller's abilities.

mod request;

use std::sync::Arc;

use crate::engine::loader::{Accept, Assignments, Delete, Insert, ListArgs, Matches, Update};
use toasty::schema::Model;
use toasty::stmt::{IntoInsert, IntoStatement, List};

use crate::api::models::model_name;
use crate::api::rows::{load_row, load_rows};
use crate::api::statement::NewValues;
use crate::api::{Action, Error, Session, running, statement};

pub use request::GuardedRequest;

/// Typed reads and writes through the caller's abilities. Each call takes
/// a Toasty query (`Post::all()`, `Post::filter(...)`,
/// `Post::filter_by_author_id(id)`, with `order_by`, `limit` and `offset`).
#[derive(Clone)]
pub struct Guarded {
    session: Arc<Session>,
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

    /// Reads the rows of a query the caller may read, up to the `default_limit`
    /// (100) unless it has a limit of its own. That may be higher, but not than
    /// the one of a rule.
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

    /// Counts the rows of a query the rules let the caller read, no more than
    /// its `limit`. Rows that an app level filter drops count as well.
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

        GuardedRequest::new(
            &self.session,
            "read",
            move |s, action| async move { s.count_rows(model, args?, &action).await },
        )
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
    ///
    /// The caller needs no right to the columns the model fills in
    /// (`#[default]`, `#[update]`, `#[auto]`), unless the value is another one
    /// every time, like the current time. Fails without a change when a row it
    /// would return hides a column that is not an `Option`.
    pub fn insert_many<I>(&self, creates: impl IntoIterator<Item = I>) -> GuardedRequest<Vec<I::Model>>
    where
        I: IntoInsert,
        I::Model: Send + 'static,
    {
        let inserts: Result<Vec<_>, Error> =
            creates.into_iter().map(rows_of).collect::<Result<Vec<_>, _>>().map(|rows| rows.concat());

        let model = <I::Model as Model>::id();

        GuardedRequest::new(&self.session, "create", move |s, action| async move {
            running::refuse_inside(&s, "guarded")?;
            let untouched = [untouched_row::<I::Model>()?, untouched_row::<I::Model>()?];
            let m = s.meta().model(model);
            let mut insert = Insert { accept: Some(loads::<I::Model>(&s)), ..Default::default() };
            for row in inserts? {
                let NewValues { set, defaults } = statement::split_insert(m, row, &untouched)?;
                insert.rows.push(set);
                insert.defaults.push(defaults);
            }

            let inserted = s.insert_rows(model, insert, &action).await?;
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
        M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement + Clone,
    {
        self.update_matching(page_of::<M>(query), assignments_of::<M, F>(set), Matches::Any)
    }

    /// Like [`update`](Self::update), but changes nothing and fails with
    /// `NOT_FOUND` when no row the caller may update and read matches.
    ///
    /// ```ignore
    /// let hidden = r.guarded.update_or_throw(Post::filter_by_author_id(id), |p| p.published(false)).await?;
    /// ```
    pub fn update_or_throw<M, Q, F>(&self, query: Q, set: F) -> GuardedRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
        F: FnOnce(M::UpdateQuery) -> M::UpdateQuery,
        M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement + Clone,
    {
        self.update_matching(page_of::<M>(query), assignments_of::<M, F>(set), Matches::Some)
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
        M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement + Clone,
    {
        self.update_matching(page_of::<M>(query), assignments_of::<M, F>(set), Matches::One).then(only_row)
    }

    /// Like [`update`](Self::update), but returns only how many rows it
    /// updated. It doesn't load them, so use it for thousands of rows. With app
    /// level filters, columns the caller may set on some rows only, or rules that
    /// read the updated table again it has to load them nevertheless.
    ///
    /// ```ignore
    /// let read = r.guarded.update_count(Note::all(), |n| n.read(true)).await?;
    /// ```
    pub fn update_count<M, Q, F>(&self, query: Q, set: F) -> GuardedRequest<u64>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
        F: FnOnce(M::UpdateQuery) -> M::UpdateQuery,
        M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement + Clone,
    {
        let (query, set) = (page_of::<M>(query), assignments_of::<M, F>(set));
        let model = M::id();

        GuardedRequest::new(&self.session, "update", move |s, action| async move {
            running::refuse_inside(&s, "guarded")?;
            let NewValues { set, defaults } = set?;
            let update = Update { rows: query?, set, defaults, action: &action, matches: Matches::Any, accept: None };
            s.update_count(model, update).await
        })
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

    /// Like [`delete`](Self::delete), but deletes nothing and fails with
    /// `NOT_FOUND` when no row the caller may delete and read matches.
    pub fn delete_or_throw<M, Q>(&self, query: Q) -> GuardedRequest<Vec<M>>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        self.delete_matching(page_of::<M>(query), Matches::Some)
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

    /// Like [`delete`](Self::delete), but returns only how many rows it
    /// deleted. It doesn't load them unless the model has an app level filter.
    pub fn delete_count<M, Q>(&self, query: Q) -> GuardedRequest<u64>
    where
        M: Model + Send + 'static,
        Q: IntoStatement<Returning = List<M>>,
    {
        let query = page_of::<M>(query);
        let model = M::id();

        GuardedRequest::new(&self.session, "delete", move |s, action| async move {
            running::refuse_inside(&s, "guarded")?;
            let delete = Delete { rows: query?, action: &action, matches: Matches::Any, accept: None };
            s.delete_count(model, delete).await
        })
    }

    /// Updates the rows of a query, as many as `matches` says.
    fn update_matching<M: Model + Send + 'static>(
        &self,
        query: Result<ListArgs, Error>,
        set: Result<NewValues, Error>,
        matches: Matches,
    ) -> GuardedRequest<Vec<M>> {
        GuardedRequest::new(&self.session, "update", move |s, action| async move {
            running::refuse_inside(&s, "guarded")?;
            let NewValues { set, defaults } = set?;
            let accept = Some(loads::<M>(&s));
            let update = Update { rows: query?, set, defaults, action: &action, matches, accept };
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
            running::refuse_inside(&s, "guarded")?;
            let accept = Some(loads::<M>(&s));
            let rows = s.delete_rows(M::id(), Delete { rows: query?, action: &action, matches, accept }).await?;
            load_rows(s.meta(), &rows)
        })
    }
}

/// The filter, order and page of a query on `M`.
fn page_of<M: Model>(query: impl IntoStatement<Returning = List<M>>) -> Result<ListArgs, Error> {
    statement::list_args(M::id(), query.into_statement().into_untyped())
}

/// The row of a write with [`Matches::One`].
fn only_row<M: Model>(rows: Vec<M>) -> Result<M, Error> {
    rows.into_iter().next().ok_or_else(|| Error::internal("the written row is missing"))
}

/// The columns `set` sets on the model's update builder.
fn assignments_of<M, F>(set: F) -> Result<NewValues, Error>
where
    M: Model,
    F: FnOnce(M::UpdateQuery) -> M::UpdateQuery,
    M::UpdateQuery: From<toasty::stmt::Query<List<M>>> + IntoStatement + Clone,
{
    let assignments = |builder: M::UpdateQuery| statement::assignments(builder.into_statement().into_untyped());
    let builder = M::UpdateQuery::from(toasty::stmt::Query::<List<M>>::all());
    let untouched = assignments(builder.clone())?;
    Ok(statement::split_update(assignments(set(builder))?, &untouched))
}

/// The rows a create builder makes.
fn rows_of<I: IntoInsert>(create: I) -> Result<Vec<Assignments>, Error> {
    statement::insert_rows(toasty::Statement::from(create.into_insert()).into_untyped())
}

/// A new row as Toasty makes it when nothing is set.
fn untouched_row<M: Model>() -> Result<Assignments, Error> {
    Ok(rows_of(M::Create::default())?.concat())
}

/// Refuses rows that can't become an `M`, while the write can still be taken
/// back.
fn loads<M: Model + 'static>(session: &Arc<Session>) -> Accept {
    let meta = session.shared_meta();
    Arc::new(move |rows| load_rows::<M>(&meta, rows).map(|_| ()))
}

/// The `NOT_FOUND` error of the `…_or_throw` calls.
fn not_found<M: Model>(what: &str) -> Error {
    Error::no_row(model_name::<M>(), what)
}
