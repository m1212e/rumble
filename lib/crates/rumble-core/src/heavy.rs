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

use toasty_core::driver::operation::TypedValue;

use crate::session::Session;
use crate::shared::Shared;
use crate::{Error, text_rows};

/// A statement is heavy with more of these plans. Compiling takes about 10 ms
/// for each, so up to here it does little harm, and most statements need no
/// settings, which cost round trips. Three levels of two relations each make 84.
const MANY_PLANS: u64 = 32;

/// How deep the count goes on doubling. Filters have at most 10 relations inside
/// each other.
const DEEPEST: u32 = 32;

/// Counts the plans Postgres makes for the subqueries it can't join.
#[derive(Default)]
pub(crate) struct PlanCount {
    /// What is compiled now can't become a join.
    unjoinable: bool,

    /// How many such subqueries are around it.
    nesting: u32,

    plans: u64,
}

/// Where a count was before a part of the statement.
pub(crate) struct Before {
    unjoinable: bool,
    nesting: u32,
}

impl PlanCount {
    /// Goes into an `OR` or another place where subqueries stay subqueries.
    pub fn enter_unjoinable(&mut self) -> Before {
        let before = self.here();
        self.unjoinable = true;
        before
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
    }

    fn here(&self) -> Before {
        Before { unjoinable: self.unjoinable, nesting: self.nesting }
    }

    pub fn is_heavy(&self) -> bool {
        self.plans > MANY_PLANS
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
        let mut db = self.executor().await?;

        // over a single connection, the settings would be those of others too
        if !statement.heavy || !self.transactions.atomic_writes {
            return text_rows::texts(&mut *db, &statement.sql, params).await;
        }

        let mut tx = db.transaction().await?;
        text_rows::texts(&mut tx, &self.settings(), vec![]).await?;
        let texts = text_rows::texts(&mut tx, &statement.sql, params).await?;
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
            let mut count = PlanCount::default();
            alternatives(&mut count, depth);
            count.plans
        };

        assert_eq!([1, 2, 3].map(plans), [4, 20, 84]);
    }

    #[test]
    fn subqueries_that_become_joins_do_not_count() {
        let mut count = PlanCount::default();
        for _ in 0..100 {
            let before = count.enter_subquery();
            count.leave(before);
        }

        assert!(!count.is_heavy());
    }
}
