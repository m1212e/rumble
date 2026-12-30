//! How many rows a document can return at most.
//!
//! Depth and complexity count fields. A list within a list within a list is
//! three fields, and a hundred rows of each are a million.

use async_graphql::parser::types::{Field, Selection, SelectionSet};
use async_graphql::registry::{MetaField, MetaType, MetaTypeName, Registry};
use async_graphql_value::Value as Written;

use super::{Prepared, Result, refusal, selected};
use crate::engine::Limits;

/// The argument of the lists rumble reads. Other fields count as one row.
const LIMIT: &str = "limit";

/// What bounds the rows of a document.
pub(crate) struct RowBound {
    /// See [`Limits::max_rows`].
    most: u64,

    /// See [`crate::engine::Builder::default_limit`]. Lists without one are not
    /// counted: nobody knows how long they are.
    per_list: Option<u64>,
}

impl RowBound {
    /// `None` where the rows are not bounded.
    pub(crate) fn new(limits: &Limits, default_limit: Option<i64>) -> Option<Self> {
        let per_list = default_limit.map(|limit| u64::try_from(limit).unwrap_or(0));
        Some(Self { most: limits.max_rows?, per_list })
    }
}

/// Refuses an operation whose lists can return more rows than `bound` allows.
pub(super) fn check(prepared: &Prepared, registry: &Registry, bound: &RowBound) -> Result<()> {
    let Some((_, operation)) = selected(&prepared.document, prepared.operation_name.as_deref()) else {
        return Ok(());
    };

    let Some(root) = super::rewrite::root_type(registry, operation.node.ty) else { return Ok(()) };
    let mut rows = Rows { registry, per_list: bound.per_list, total: 0 };
    rows.add(&operation.node.selection_set.node, root, 1);

    if rows.total > bound.most {
        return Err(refusal(format!(
            "the document can return {} rows, more than {}: give its lists a smaller `limit` (limits.maxRows)",
            rows.total, bound.most
        )));
    }

    Ok(())
}

/// Adds up the rows of an operation that has no fragments and variables left.
struct Rows<'r> {
    registry: &'r Registry,
    per_list: Option<u64>,
    total: u64,
}

impl Rows<'_> {
    /// Counts the rows `set` selects for `parents` objects of the type `parent`.
    fn add(&mut self, set: &SelectionSet, parent: &str, parents: u64) {
        let Some(fields) = self.registry.types.get(parent).and_then(MetaType::fields) else { return };
        for selection in &set.items {
            let Selection::Field(field) = &selection.node else { continue };
            let selects_rows = !field.node.selection_set.node.items.is_empty();
            let Some(meta) = fields.get(field.node.name.node.as_str()).filter(|_| selects_rows) else { continue };
            let Some(each) = self.rows_of(&field.node, meta) else { continue };

            let rows = parents.saturating_mul(each);
            self.total = self.total.saturating_add(rows);
            self.add(&field.node.selection_set.node, MetaTypeName::concrete_typename(&meta.ty), rows);
        }
    }

    /// How many rows a field returns at most for one row of its parent; `None`
    /// for a list without a limit.
    fn rows_of(&self, field: &Field, meta: &MetaField) -> Option<u64> {
        if !meta.args.contains_key(LIMIT) {
            return Some(1);
        }

        let asked = field.get_argument(LIMIT).and_then(|limit| match &limit.node {
            // a negative one reads no rows
            Written::Number(limit) => Some(limit.as_u64().unwrap_or(0)),
            _ => None,
        });

        asked.into_iter().chain(self.per_list).min()
    }
}
