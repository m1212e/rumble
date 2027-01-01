//! What the rule for tables made at runtime is asked, and what it answers:
//! names and values, as there is no Rust type for these tables.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::api::{BoxFuture, Ctx, Error, Json};
use crate::engine::Caller;

/// How many tables the rule is asked for at once.
pub(super) const ASKED_AT_ONCE: usize = 1000;

/// The rule of the app.
pub(super) type Rules = Arc<dyn Fn(Ctx, RuntimeTables) -> BoxFuture<Result<Vec<TableGrant>, Error>> + Send + Sync>;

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

/// Lets a caller read rows of a table. Several for one table add up.
#[derive(Debug, Clone, PartialEq)]
pub struct TableGrant {
    /// The name in the database.
    pub(super) table: String,

    /// Conditions; every row without.
    pub(super) rows: Option<Json>,

    /// Every column without.
    pub(super) columns: Option<Vec<String>>,
}

impl TableGrant {
    /// Every row of the table `table`, as Postgres calls it.
    pub fn all(table: impl Into<String>) -> Self {
        Self { table: table.into(), rows: None, columns: None }
    }

    /// The rows that match `conditions`, in the form clients filter with:
    /// `{"department": {"eq": "sales"}, "OR": [..]}`. They may follow relations:
    /// `{"region": {"country": {"eq": "DE"}}}`. A condition that says nothing, or
    /// names what the table doesn't have, fails every read of the table.
    ///
    /// They see every column and row, also those the caller can't. So whoever
    /// writes conditions can find out by them what they may not read.
    pub fn rows(table: impl Into<String>, conditions: Json) -> Self {
        Self { rows: Some(conditions), ..Self::all(table) }
    }

    /// Only these columns, by their names in the API or in the database; `region`
    /// means the column that leads to the region. Without any, it grants nothing.
    ///
    /// The caller finds the others in no schema. A query that names one gets null, or
    /// an error if it is never null, so that an app can ask the same for everyone.
    pub fn columns<S: Into<String>>(self, columns: impl IntoIterator<Item = S>) -> Self {
        Self { columns: Some(columns.into_iter().map(Into::into).collect()), ..self }
    }
}

/// Asks what `caller` may read of the tables with these `names` in the database.
pub(super) async fn ask(rules: &Rules, caller: &Caller, names: Vec<String>) -> Result<Granted, Error> {
    let mut granted = Granted::new();
    for names in names.chunks(ASKED_AT_ONCE) {
        let asked = RuntimeTables { names: names.to_vec(), is_ai: caller.is_ai };
        let names: BTreeSet<&String> = names.iter().collect();
        for grant in rules(caller.ctx.clone(), asked).await? {
            let is_empty = grant.columns.as_ref().is_some_and(Vec::is_empty);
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
