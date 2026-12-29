//! Statements whose cost Postgres overrates.
//!
//! For an `EXISTS` it can't turn into a join (under an `OR`, say), Postgres
//! makes two plans: one that runs for each row, and one that runs once and
//! remembers the keys. It mostly runs the second, but counts the cost of the
//! first, times the rows, and once more for every level of nesting. So a filter
//! of 1 KB that takes 2 ms looks like hours of work, and Postgres compiles it to
//! machine code first (JIT), which takes seconds and can't be cancelled.
//!
//! The compiler counts those plans while it writes a statement. Heavy ones run
//! without JIT, and Postgres itself ends them after the query timeout, so they
//! don't keep a connection when nobody waits any more.
//!
//! What Postgres can join is a problem of its own: it looks for the best order
//! of all joins of a query, for minutes with 100 of them. So a query gets only
//! some, and the subqueries after those stay subqueries.

use toasty_core::driver::operation::TypedValue;

use crate::graphql::Limits;
use crate::overdue::as_timeout;
use crate::session::Session;
use crate::shared::Shared;
use crate::{Error, text_rows};

/// How deep the count goes on doubling. Filters have at most 10 relations inside
/// each other.
const DEEPEST: u32 = 32;

/// Counts the plans Postgres makes for the subqueries it can't join, and the
/// tables of those it can.
pub(crate) struct PlanCount {
    /// See [`Limits::max_filter_joins`].
    most_joins: usize,

    /// A statement is heavy with more of these plans, see
    /// [`Limits::max_jit_subqueries`]. Up to here compiling does little harm,
    /// and the settings of a heavy one cost round trips. Three levels of two
    /// relations each make 84.
    many_plans: u64,

    /// What is compiled now can't become a join.
    unjoinable: bool,

    /// How many such subqueries are around it.
    nesting: u32,

    plans: u64,

    /// How many tables the query that is compiled now joins.
    joins: usize,
}

/// How Postgres runs an `EXISTS`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Exists {
    /// It decides, and makes it a join if it can.
    AsWritten,

    /// As a subquery, although it could be a join.
    KeptApart,
}

/// Where a count was before a part of the statement.
pub(crate) struct Before {
    unjoinable: bool,
    nesting: u32,

    /// Unless the part joins the query around it.
    joins: Option<usize>,
}

impl PlanCount {
    pub fn new(limits: &Limits) -> Self {
        Self {
            most_joins: limits.max_filter_joins.unwrap_or(usize::MAX),
            many_plans: limits.max_jit_subqueries.unwrap_or(u64::MAX),
            unjoinable: false,
            nesting: 0,
            plans: 0,
            joins: 0,
        }
    }

    /// Goes into an `OR` or another place where subqueries stay subqueries.
    pub fn enter_unjoinable(&mut self) -> Before {
        let before = self.here();
        self.unjoinable = true;
        before
    }

    /// Goes into the condition of a query.
    pub fn enter_query(&mut self) -> Before {
        let before = Before { joins: Some(self.joins), ..self.here() };
        self.joins = 0;
        before
    }

    /// Goes into an `EXISTS` over so many tables.
    pub fn enter_exists(&mut self, tables: usize) -> (Exists, Before) {
        let is_joined = !self.unjoinable && self.joins + tables <= self.most_joins;
        if is_joined {
            self.joins += tables;
            return (Exists::AsWritten, self.enter_subquery());
        }

        let before = Before { joins: Some(self.joins), ..self.here() };
        let exists = if self.unjoinable { Exists::AsWritten } else { Exists::KeptApart };
        self.unjoinable = true;
        self.enter_subquery();
        // those in it can join its own tables
        self.joins = tables - 1;
        (exists, before)
    }

    /// Goes into a subquery. Those in it are planned with each of its plans.
    pub fn enter_subquery(&mut self) -> Before {
        let before = self.here();
        if self.unjoinable {
            self.nesting = (self.nesting + 1).min(DEEPEST);
            self.plans += 1 << self.nesting;
        }

        self.unjoinable = false;
        before
    }

    pub fn leave(&mut self, before: Before) {
        self.unjoinable = before.unjoinable;
        self.nesting = before.nesting;
        self.joins = before.joins.unwrap_or(self.joins);
    }

    fn here(&self) -> Before {
        Before { unjoinable: self.unjoinable, nesting: self.nesting, joins: None }
    }

    pub fn is_heavy(&self) -> bool {
        self.plans > self.many_plans
    }
}

/// A statement whose rows are one text column each.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Text {
    pub sql: String,
    pub heavy: bool,
}

impl Shared {
    /// Runs a statement outside of transactions.
    pub async fn texts(&self, statement: &Text, params: Vec<TypedValue>) -> Result<Vec<String>, Error> {
        // over a single connection, the settings would be those of others too
        if !statement.heavy || !self.transactions.atomic_writes {
            return self.light_texts(&statement.sql, params).await.map_err(as_timeout);
        }

        self.heavy_texts(&statement.sql, params).await.map_err(as_timeout)
    }

    async fn light_texts(&self, sql: &str, params: Vec<TypedValue>) -> Result<Vec<String>, Error> {
        match &self.overdue {
            // a connection of its own, which it keeps while it runs
            Some(overdue) => overdue.texts(self.connection().await?, sql, params).await,
            None => text_rows::texts(&mut *self.executor().await?, sql, params).await,
        }
    }

    async fn heavy_texts(&self, sql: &str, params: Vec<TypedValue>) -> Result<Vec<String>, Error> {
        let mut db = self.executor().await?;
        let mut tx = db.transaction().await?;
        text_rows::texts(&mut tx, &self.settings(), vec![]).await?;
        let texts = text_rows::texts(&mut tx, sql, params).await?;
        tx.commit().await?;
        Ok(texts)
    }

    /// Sets what a heavy statement needs until its transaction ends. A shorter
    /// timeout of the host stays.
    fn settings(&self) -> String {
        let Some(timeout) = self.limits.query_timeout else { return NO_JIT.into() };
        // 0 is no timeout
        let timeout = timeout.as_millis().clamp(1, i32::MAX as u128);
        let current = "extract(epoch FROM current_setting('statement_timeout')::interval) * 1000";
        let shorter = format!("least(nullif({current}, 0), {timeout})::int::text");
        format!("{NO_JIT} || set_config('statement_timeout', {shorter}, true)")
    }
}

const NO_JIT: &str = "SELECT set_config('jit', 'off', true)";

impl Session {
    /// Runs a statement in this session's transaction, or outside of any.
    pub(crate) async fn texts(&self, statement: &Text, params: Vec<TypedValue>) -> Result<Vec<String>, Error> {
        if self.tx.is_none() {
            return self.shared.texts(statement, params).await;
        }

        let mut db = self.db().await?;
        if statement.heavy {
            // no timeout: writes are not cut, and it would hold for the
            // statements of the host as well
            text_rows::texts(&mut *db, NO_JIT, vec![]).await?;
        }

        text_rows::texts(&mut *db, &statement.sql, params).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two subqueries in an `OR`, with `depth` levels of the same in each.
    fn alternatives(count: &mut PlanCount, depth: usize) {
        if depth == 0 {
            return;
        }

        let or = count.enter_unjoinable();
        for _ in 0..2 {
            let subquery = count.enter_subquery();
            alternatives(count, depth - 1);
            count.leave(subquery);
        }

        count.leave(or);
    }

    #[test]
    fn plans_double_with_every_level() {
        let plans = |depth| {
            let mut count = PlanCount::new(&Limits::default());
            alternatives(&mut count, depth);
            count.plans
        };

        assert_eq!([1, 2, 3].map(plans), [4, 20, 84]);
    }

    #[test]
    fn subqueries_that_become_joins_do_not_count() {
        let mut count = PlanCount::new(&Limits::default());
        for _ in 0..100 {
            let before = count.enter_subquery();
            count.leave(before);
        }

        assert!(!count.is_heavy());
    }

    #[test]
    fn a_query_joins_some_and_keeps_the_rest_apart() {
        let mut count = PlanCount::new(&Limits::default());
        let exists = |count: &mut PlanCount| {
            let (exists, before) = count.enter_exists(1);
            count.leave(before);
            exists
        };

        let query = count.enter_query();
        for _ in 0..10 {
            assert_eq!(exists(&mut count), Exists::AsWritten);
        }

        let (one_more, before) = count.enter_exists(1);
        assert_eq!(one_more, Exists::KeptApart);
        // a query of its own
        assert_eq!(exists(&mut count), Exists::AsWritten);
        count.leave(before);

        assert_eq!(exists(&mut count), Exists::KeptApart);
        count.leave(query);
        assert_eq!(exists(&mut count), Exists::AsWritten);
    }
}
