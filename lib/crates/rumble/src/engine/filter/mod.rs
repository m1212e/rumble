//! Filters: building Toasty expressions.

mod fitting;
mod null_as_false;
mod only_values;
mod paths;
pub(crate) mod search;

use toasty_core::schema::app::ModelId;
pub use toasty_core::stmt::BinaryOp as Op;
use toasty_core::stmt::{Expr, Path, Query, Value};

pub(crate) use self::fitting::{filter_for_toasty, fit_for_toasty};
pub(crate) use self::null_as_false::null_as_false;
pub(crate) use self::only_values::only_values;
pub(crate) use self::paths::{FieldPath, constant, fields_read, models_read, whole_enum};

pub fn compare(path: Path, op: Op, value: Value) -> Expr {
    Expr::binary_op(path.into_stmt(), op, value)
}

pub fn in_list(path: Path, values: Vec<Value>) -> Expr {
    if values.is_empty() {
        return never();
    }

    Expr::in_list(path.into_stmt(), Expr::Value(Value::List(values)))
}

pub fn not_in_list(path: Path, values: Vec<Value>) -> Expr {
    if values.is_empty() {
        return always();
    }

    Expr::not(in_list(path, values))
}

pub fn is_null(path: Path) -> Expr {
    Expr::is_null(path.into_stmt())
}

pub fn is_not_null(path: Path) -> Expr {
    Expr::is_not_null(path.into_stmt())
}

pub fn like(path: Path, pattern: String) -> Expr {
    Expr::like(path.into_stmt(), Value::String(pattern))
}

pub fn ilike(path: Path, pattern: String) -> Expr {
    Expr::ilike(path.into_stmt(), Value::String(pattern))
}

/// At least one row of a has-many relation matches `filter`.
pub fn any(path: Path, target: ModelId, filter: Expr) -> Expr {
    let mut query = Query::new_select(target, filter);
    query.single = false;
    Expr::in_subquery(path.into_stmt(), query)
}

pub fn and(operands: Vec<Expr>) -> Expr {
    let operands: Vec<Expr> = operands.into_iter().filter(|e| !is_always(e)).collect();
    if operands.iter().any(is_never) {
        return never();
    }

    match operands.len() {
        0 => always(),
        1 => operands.into_iter().next().unwrap(),
        _ => Expr::and_from_vec(operands),
    }
}

pub fn or(operands: Vec<Expr>) -> Expr {
    let operands: Vec<Expr> = operands.into_iter().filter(|e| !is_never(e)).collect();
    if operands.iter().any(is_always) {
        return always();
    }

    match operands.len() {
        0 => never(),
        1 => operands.into_iter().next().unwrap(),
        _ => Expr::or_from_vec(operands),
    }
}

pub fn not(expr: Expr) -> Expr {
    match expr {
        Expr::Value(Value::Bool(b)) => Expr::Value(Value::Bool(!b)),
        e => Expr::not(e),
    }
}

pub fn always() -> Expr {
    Expr::Value(Value::Bool(true))
}

pub fn never() -> Expr {
    Expr::Value(Value::Bool(false))
}

pub(crate) fn is_always(e: &Expr) -> bool {
    matches!(e, Expr::Value(Value::Bool(true)))
}

pub(crate) fn is_never(e: &Expr) -> bool {
    matches!(e, Expr::Value(Value::Bool(false)))
}
