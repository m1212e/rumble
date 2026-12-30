//! Comparisons with the times clients see, which end at the millisecond while
//! Postgres keeps microseconds: `eq` finds the row a time was read from, and `gt`
//! doesn't return it again.

use async_graphql::Value as Gql;
use toasty_core::stmt::{Expr, Path};

use super::{items, operand};
use crate::engine::Error;
use crate::engine::filter::{self, Op};
use crate::engine::meta::{ColumnMeta, Meta};
use crate::engine::time_text::millisecond_of;

/// The condition of an operator on a column that is
/// [`finer_than_clients_see`](ColumnMeta::finer_than_clients_see). `None` where
/// the plain comparison is right: for other operators, and for a time with
/// microseconds, as whoever sends it knows them.
pub(super) fn operator(meta: &Meta, path: &Path, c: &ColumnMeta, name: &str, arg: &Gql) -> Result<Option<Expr>, Error> {
    // the bare column, so that an index on it helps
    let compare = |op, value: &Gql| Ok::<_, Error>(filter::compare(path.clone(), op, operand(meta, c, value)?));
    let same = |arg: &Gql| match bounds(arg) {
        Some((start, end)) => Ok(filter::and(vec![compare(Op::Ge, &start)?, compare(Op::Lt, &end)?])),
        None => compare(Op::Eq, arg),
    };

    let any = || Ok::<_, Error>(filter::or(items(arg).iter().map(same).collect::<Result<_, _>>()?));
    Ok(Some(match (name, bounds(arg)) {
        ("eq", _) => same(arg)?,
        ("ne", _) => filter::not(same(arg)?),
        ("in", _) => any()?,
        ("notIn", _) => filter::not(any()?),
        ("gt", Some((_, end))) => compare(Op::Ge, &end)?,
        ("gte", Some((start, _))) => compare(Op::Ge, &start)?,
        ("lt", Some((start, _))) => compare(Op::Lt, &start)?,
        ("lte", Some((_, end))) => compare(Op::Lt, &end)?,
        _ => return Ok(None),
    }))
}

/// The start of a client's millisecond, and that of the next one.
fn bounds(time: &Gql) -> Option<(Gql, Gql)> {
    let Gql::String(text) = time else { return None };
    millisecond_of(text).map(|(start, end)| (start.into(), end.into()))
}
