//! The values a filter limits a field to.

use toasty_core::stmt::{BinaryOp, Expr, Value};

use super::paths::{FieldPath, constant};

/// The values of `field` that the filter names, `field = 1` or
/// `field IN (1, 2)`; no other row passes it. `None` when it names none.
pub(crate) fn only_values(filter: &Expr, field: usize) -> Option<Vec<Value>> {
    let is_field = |e: &Expr| FieldPath::of(e).is_some_and(|path| path.nesting == 0 && path.steps == [field]);
    match filter {
        Expr::And(and) => and.operands.iter().find_map(|operand| only_values(operand, field)),
        Expr::BinaryOp(b) if b.op == BinaryOp::Eq && is_field(&b.lhs) => Some(vec![constant(&b.rhs)?]),
        Expr::InList(i) if is_field(&i.expr) => match constant(&i.list)? {
            Value::List(values) => Some(values),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use toasty_core::schema::app::ModelId;
    use toasty_core::stmt::Path;

    use super::super::{and, compare, in_list, not, or};
    use super::*;

    #[test]
    fn values_a_filter_names() {
        let path = |field| Path::field(ModelId(0), field);
        let is = |field, n: i64| compare(path(field), BinaryOp::Eq, n.into());
        let named = |filter: Expr| only_values(&filter, 0);

        assert_eq!(named(is(0, 1)), Some(vec![1i64.into()]));
        assert_eq!(named(in_list(path(0), vec![1i64.into(), 2i64.into()])), Some(vec![1i64.into(), 2i64.into()]));
        assert_eq!(named(and(vec![is(1, 5), is(0, 1)])), Some(vec![1i64.into()]));
        assert_eq!(named(is(1, 1)), None);
        assert_eq!(named(or(vec![is(0, 1), is(1, 5)])), None);
        assert_eq!(named(not(is(0, 1))), None);
        assert_eq!(named(compare(path(0), BinaryOp::Gt, 1i64.into())), None);
    }
}
