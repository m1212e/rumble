//! Conditions that are false where SQL answers null.

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{self, Expr, Value};

use super::paths::{FieldPath, constant};
use super::{and, not, or};
use crate::engine::meta::Meta;

/// `e`, false instead of null: SQL answers `owner_id = 'u1'` with null on
/// rows without an owner, and `NOT` leaves a null as it is. `e` reads rows of
/// `model`.
pub(crate) fn null_as_false(meta: &Meta, model: ModelId, e: Expr) -> Expr {
    known_to_be(true, e, &|e| never_null(meta, model, e))
}

/// True where `e` is `answer`, false where it is the other one or null. Asks
/// the columns of the comparisons where that is enough, which an index can answer.
fn known_to_be(answer: bool, e: Expr, never_null: &dyn Fn(&Expr) -> bool) -> Expr {
    let each = |operands: Vec<Expr>| operands.into_iter().map(|o| known_to_be(answer, o, never_null)).collect();
    let answered = |e: Expr| if answer { e } else { not(e) };

    match e {
        Expr::Value(Value::Bool(b)) => Expr::Value(Value::Bool(b == answer)),
        Expr::Not(n) => known_to_be(!answer, *n.expr, never_null),
        Expr::And(e) if answer => and(each(e.operands)),
        Expr::And(e) => or(each(e.operands)),
        Expr::Or(e) if answer => or(each(e.operands)),
        Expr::Or(e) => and(each(e.operands)),
        e if never_null(&e) => answered(e),
        e => {
            let mut conditions = known_operands(&e).unwrap_or_else(|| vec![Expr::is_not_null(e.clone())]);
            conditions.push(answered(e));
            and(conditions)
        }
    }
}

/// The null checks that tell whether a comparison of a column with a value is
/// null; `None` for any other expression, such as one that compares a struct,
/// where any of its columns may be null.
fn known_operands(e: &Expr) -> Option<Vec<Expr>> {
    let (column, value) = match e {
        Expr::BinaryOp(b) => (&b.lhs, &b.rhs),
        Expr::InList(i) => (&i.expr, &i.list),
        Expr::Like(l) => (&l.expr, &l.pattern),
        Expr::StartsWith(s) => (&s.expr, &s.prefix),
        _ => return None,
    };

    let known = match constant(value)? {
        Value::Null => false,
        Value::Record(_) => return None,
        Value::List(items) if items.iter().any(|item| matches!(item, Value::Record(_))) => return None,
        Value::List(items) => !items.iter().any(Value::is_null),
        _ => true,
    };

    (known && FieldPath::of(column).is_some()).then(|| vec![Expr::is_not_null((**column).clone())])
}

/// Null checks, and what is asked of related rows: there is one or not. A path
/// into an embedded struct stays on the row, and may be null.
fn never_null(meta: &Meta, model: ModelId, e: &Expr) -> bool {
    let is_related = |p: &stmt::ExprProject| {
        FieldPath::projected(p).is_some_and(|path| meta.model(model).relation_by_index(path.steps[0]).is_some())
    };

    match e {
        Expr::IsNull(_) | Expr::InSubquery(_) | Expr::Exists(_) => true,
        Expr::BinaryOp(b) => {
            matches!((b.lhs.as_ref(), b.rhs.as_ref()), (Expr::Project(p), Expr::Value(v)) if !v.is_null() && is_related(p))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use toasty_core::stmt::Path;

    use super::*;
    use crate::engine::filter::{always, never};

    /// A column that may be null.
    fn column(index: usize) -> Expr {
        Path::field(ModelId(0), index).into_stmt()
    }

    /// Every expression made of two more levels of `NOT`, `AND` and `OR`.
    fn expressions() -> Vec<Expr> {
        let list = Value::List(vec![Value::Bool(true)]);
        let mut all = vec![
            always(),
            never(),
            Expr::eq(column(0), Value::Bool(true)),
            Expr::in_list(column(1), Expr::Value(list)),
            Expr::is_null(column(0)),
        ];

        for _ in 0..2 {
            let pairs: Vec<_> = all.iter().flat_map(|a| all.iter().map(move |b| vec![a.clone(), b.clone()])).collect();
            all.extend(all.clone().into_iter().map(Expr::not));
            all.extend(pairs.iter().cloned().map(Expr::and_from_vec));
            all.extend(pairs.into_iter().map(Expr::or_from_vec));
        }

        all
    }

    /// What SQL answers for a row with these columns.
    fn answer(e: &Expr, row: [Option<bool>; 2]) -> Option<bool> {
        let any = |operands: &[Expr], found: bool| {
            let answers: Vec<_> = operands.iter().map(|o| answer(o, row)).collect();
            let all_known = answers.iter().all(Option::is_some);
            if answers.contains(&Some(found)) { Some(found) } else { all_known.then_some(!found) }
        };

        match e {
            Expr::Value(Value::Bool(b)) => Some(*b),
            Expr::Not(n) => answer(&n.expr, row).map(|b| !b),
            Expr::And(e) => any(&e.operands, false),
            Expr::Or(e) => any(&e.operands, true),
            Expr::BinaryOp(b) => answer(&b.lhs, row),
            Expr::InList(i) => answer(&i.expr, row),
            Expr::IsNull(n) => Some(answer(&n.expr, row).is_none() != n.negated),
            column => row[FieldPath::of(column).unwrap().steps[0]],
        }
    }

    #[test]
    fn a_rule_that_is_null_holds_neither_way() {
        let values = [None, Some(false), Some(true)];
        let rows: Vec<_> = values.iter().flat_map(|a| values.map(|b| [*a, b])).collect();
        for e in expressions() {
            for expected in [true, false] {
                let known = known_to_be(expected, e.clone(), &|e| matches!(e, Expr::IsNull(_)));
                for row in &rows {
                    assert_eq!(answer(&known, *row), Some(answer(&e, *row) == Some(expected)), "{e:?} for {row:?}");
                }
            }
        }
    }
}
