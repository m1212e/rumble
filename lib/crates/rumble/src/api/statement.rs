//! Reads Toasty statements, for [`crate::Guarded`] to run them through the
//! caller's abilities.

use crate::engine::loader::{Assignments, ListArgs};
use crate::engine::meta::ModelMeta;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{
    Assignment, Direction, Expr, ExprSet, InsertTarget, Limit, Returning, Source, Statement, Value,
};

use crate::Error;

fn unsupported(what: &str) -> Error {
    Error::new(format!("`guarded` can't run {what}"))
}

/// The filter, order and page of a Toasty query on `model`.
pub(crate) fn list_args(model: ModelId, statement: Statement) -> Result<ListArgs, Error> {
    let Statement::Query(query) = statement else { return Err(unsupported("this statement")) };
    let ExprSet::Select(select) = query.body else { return Err(unsupported("this query")) };
    if matches!(&select.returning, Returning::Model { include } if !include.is_empty()) {
        return Err(unsupported("`include`; read the related rows with a call of their own"));
    }

    match &select.source {
        Source::Model(m) if m.id == model && m.via.is_none() => {}
        _ => return Err(unsupported("queries through a relation; filter by the foreign key instead")),
    }

    let order = query
        .order_by
        .map(|o| o.exprs.into_iter().map(|e| (e.expr, e.order.unwrap_or(Direction::Asc))).collect())
        .unwrap_or_default();

    let int = |e: Expr| match e {
        Expr::Value(Value::I64(n)) => Ok(n),
        Expr::Value(Value::U64(n)) => Ok(n as i64),
        Expr::Value(Value::I32(n)) => Ok(n as i64),
        Expr::Value(Value::U32(n)) => Ok(n as i64),
        other => Err(Error::new(format!("`guarded` can't page by {other:?}"))),
    };

    let (limit, offset) = match query.limit {
        None => (None, None),
        Some(Limit::Offset(page)) => (Some(int(page.limit)?), page.offset.map(int).transpose()?),
        Some(Limit::Cursor(_)) => return Err(unsupported("cursor pagination")),
    };

    Ok(ListArgs { filter: select.filter.expr, order, limit, offset })
}

/// The rows of a Toasty insert, as the columns each sets.
pub(crate) fn insert_rows(statement: Statement) -> Result<Vec<Assignments>, Error> {
    let Statement::Insert(insert) = statement else { return Err(unsupported("this statement")) };
    if !matches!(insert.target, InsertTarget::Model(_)) {
        return Err(unsupported("an insert through a relation; set the foreign key instead"));
    }

    let ExprSet::Values(values) = insert.source.body else { return Err(unsupported("this insert")) };

    let columns = |row| match row {
        Expr::Record(record) => Ok(record.fields.into_iter().enumerate().collect()),
        _ => Err(unsupported("this insert")),
    };

    values.rows.into_iter().map(columns).collect()
}

/// What a write sets.
pub(crate) struct NewValues {
    /// By the caller, who needs the right to these columns.
    pub set: Assignments,

    /// By the model.
    pub defaults: Assignments,
}

/// Splits a new row into what the caller sets, and what Toasty fills in for
/// columns it leaves out. `untouched` are two rows nobody set anything of: a
/// default that differs between them, like the time, counts as the caller's.
pub(crate) fn split_insert(m: &ModelMeta, row: Assignments, untouched: &[Assignments; 2]) -> Result<NewValues, Error> {
    let is_default = |set: &(usize, Expr)| untouched.iter().all(|blank| blank.contains(set));
    let (defaults, set): (Assignments, Assignments) = row.into_iter().partition(is_default);
    if set.iter().any(|(index, _)| m.column_by_index(*index).is_none()) {
        return Err(Error::new(format!(
            "`guarded` inserts one model at a time: insert the related rows of `{}` on their own",
            m.name
        )));
    }

    // Toasty has a null for every column left out: right for one that can be
    // null, and up to the database for any other
    let is_filled = |(index, value): &(usize, Expr)| match value {
        Expr::Default => false,
        Expr::Value(Value::Null) => m.column_by_index(*index).is_some_and(|c| c.nullable),
        _ => m.column_by_index(*index).is_some(),
    };

    Ok(NewValues { set, defaults: defaults.into_iter().filter(is_filled).collect() })
}

/// Splits what an update sets into the caller's part and what the model sets
/// on every update, which `untouched` holds.
pub(crate) fn split_update(all: Assignments, untouched: &Assignments) -> NewValues {
    let (set, defaults) = all.into_iter().partition(|set| !untouched.contains(set));
    NewValues { set, defaults }
}

/// The columns a Toasty update sets.
pub(crate) fn assignments(statement: Statement) -> Result<Assignments, Error> {
    let Statement::Update(update) = statement else { return Err(Error::new("expected an update")) };

    update
        .assignments
        .into_iter()
        .map(|(projection, assignment)| match (projection.as_ref(), assignment) {
            ([index], Assignment::Set(expr)) => Ok((*index, expr)),
            _ => Err(Error::new("`guarded` only sets whole columns, and embedded structs as a whole")),
        })
        .collect()
}
