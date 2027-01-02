//! What the rule for tables made at runtime is asked, and what it answers:
//! names and values, as there is no Rust type for these tables.

use std::collections::{BTreeMap, BTreeSet};

use super::condition::Condition;
use super::rule::AnyRule;
use crate::api::Error;
use crate::engine::Caller;

/// How many tables the rule is asked for at once.
pub(super) const ASKED_AT_ONCE: usize = 1000;

/// What the rule grants a caller, by the names of the tables in the database.
/// One without a grant is missing.
pub(super) type Granted = BTreeMap<String, Vec<TableGrant>>;

/// The tables a caller wants to read.
#[derive(Debug, Clone)]
pub struct RuntimeTables {
    names: Vec<String>,
    is_ai: bool,
}

impl RuntimeTables {
    /// Their names in the database, at most 1,000.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// An AI agent is calling.
    pub fn is_ai(&self) -> bool {
        self.is_ai
    }
}

/// Lets a caller read a table, or a part of it: several for one table add up.
///
/// ```ignore
/// TableGrant::read("visits").columns(["id", "guest", "site_id"]).when(field("site_id").to("terminal").eq("T1"))
/// ```
///
/// Everything in it has its name in the database. Those that comments give don't
/// count: whoever renames a column would give away another one with it.
#[derive(Debug, Clone, PartialEq)]
pub struct TableGrant {
    pub(super) table: String,

    /// All of them have to match.
    pub(super) conditions: Vec<Condition>,

    /// Every column without.
    pub(super) columns: Option<BTreeSet<String>>,
}

impl TableGrant {
    /// Every row and column of the table.
    pub fn read(table: impl Into<String>) -> Self {
        Self { table: table.into(), conditions: vec![], columns: None }
    }

    /// Only the rows that match: a [`Condition`] made with [`field`](super::field),
    /// or one in JSON. When called again, the rows have to match all of them. One
    /// that says nothing, or names what the table doesn't have, fails every read of
    /// the table.
    pub fn when(mut self, condition: impl Into<Condition>) -> Self {
        self.conditions.push(condition.into());
        self
    }

    /// Only these columns; `site_id` is the way to the site as well. When called
    /// again, those that are in all of the calls. Without any, it grants nothing. One
    /// that the table doesn't have (any more) is left out. One that references a table has
    /// the type `ID`, also for a caller who may not read that table.
    ///
    /// The caller finds the others in no schema. A query that names one gets null, or
    /// an error if it is never null, so that an app can ask the same for everyone.
    pub fn columns<S: Into<String>>(mut self, columns: impl IntoIterator<Item = S>) -> Self {
        let mut columns: BTreeSet<String> = columns.into_iter().map(Into::into).collect();
        if let Some(before) = &self.columns {
            columns.retain(|column| before.contains(column));
        }

        self.columns = Some(columns);
        self
    }
}

/// Asks what `caller` may read of the tables with these `names` in the database.
pub(super) async fn ask(
    rule: &AnyRule,
    stored: Option<&toasty::Db>,
    caller: &Caller,
    names: Vec<String>,
) -> Result<Granted, Error> {
    let mut granted = Granted::new();
    for names in names.chunks(ASKED_AT_ONCE) {
        let asked = RuntimeTables { names: names.to_vec(), is_ai: caller.is_ai };
        let names: BTreeSet<&String> = names.iter().collect();
        for grant in rule.ask(caller.ctx.clone(), asked, stored).await? {
            let is_empty = grant.columns.as_ref().is_some_and(BTreeSet::is_empty);
            if !is_empty && names.contains(&grant.table) {
                granted.entry(grant.table.clone()).or_default().push(grant);
            }
        }
    }

    Ok(granted)
}

/// The columns that any of the grants shows; `None` for all.
pub(super) fn shown(grants: &[TableGrant]) -> Option<BTreeSet<String>> {
    let columns = grants.iter().map(|grant| grant.columns.as_ref());
    Some(columns.collect::<Option<Vec<_>>>()?.into_iter().flatten().cloned().collect())
}
