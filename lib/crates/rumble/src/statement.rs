//! Reads Toasty statements, for [`crate::Guarded`] to run them through the
//! caller's abilities.

use rumble_core::loader::ListArgs;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Assignment, Direction, Expr, ExprSet, Limit, Source, Statement, Value};

use crate::{Error, Meta};

/// The filter, order and page of a Toasty query on `model`.
pub(crate) fn list_args(model: ModelId, statement: Statement) -> Result<ListArgs, Error> {
    let unsupported = |what: &str| Error::new(format!("`guarded` can't run {what}"));
    let Statement::Query(query) = statement else { return Err(unsupported("this statement")) };
    let ExprSet::Select(select) = query.body else { return Err(unsupported("this query")) };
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
pub(crate) fn insert_rows(meta: &Meta, model: ModelId, statement: Statement) -> Result<Vec<Vec<(usize, Expr)>>, Error> {
    let Statement::Insert(insert) = statement else { return Err(Error::new("expected an insert")) };
    let ExprSet::Values(values) = insert.source.body else {
        return Err(Error::new("`guarded` can't run this insert"));
    };

    let m = meta.model(model);

    values
        .rows
        .into_iter()
        .map(|row| {
            let Expr::Record(record) = row else { return Err(Error::new("`guarded` can't run this insert")) };
            let mut fields = Vec::new();
            for (index, expr) in record.fields.into_iter().enumerate() {
                if matches!(expr, Expr::Default | Expr::Value(Value::Null)) {
                    continue;
                }

                if m.column_by_index(index).is_none() {
                    return Err(Error::new(format!(
                        "`guarded` inserts one model at a time: insert the related rows of `{}` on their own",
                        m.name
                    )));
                }

                fields.push((index, expr));
            }

            Ok(fields)
        })
        .collect()
}

/// The columns a Toasty update sets.
pub(crate) fn assignments(statement: Statement) -> Result<Vec<(usize, Expr)>, Error> {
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
