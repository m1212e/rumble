//! The fuzzy search of pg_trgm, `%` and `<->`, which Toasty has no expressions
//! for. Those here stand for them, and only the planner reads them.

use toasty_core::stmt::{BinaryOp, Expr, ExprBinaryOp, ExprLike, Path, Value};

/// The escape character of a `LIKE` that stands for `%`. No text in Postgres
/// holds it.
const MATCHES: char = '\0';

/// `column % term`: the column is similar to the term.
pub(crate) fn matches(column: Path, term: &str) -> Expr {
    Expr::Like(ExprLike {
        expr: Box::new(column.into_stmt()),
        pattern: Box::new(term.into()),
        escape: Some(MATCHES),
        case_insensitive: false,
    })
}

/// The term of [`matches`], `None` for any other `LIKE`.
pub(crate) fn match_term(like: &ExprLike) -> Option<&str> {
    if like.escape == Some(MATCHES) { text_of(&like.pattern) } else { None }
}

/// The summed distance of the columns to the term, each from 0 for the same text
/// to 1 for nothing in common. `None` without columns.
pub(crate) fn distance(columns: Vec<Path>, term: &str) -> Option<Expr> {
    // no other text is subtracted from
    let distances = columns.into_iter().map(|c| Expr::binary_op(c.into_stmt(), BinaryOp::Sub, term));
    distances.reduce(|sum, distance| Expr::binary_op(sum, BinaryOp::Add, distance))
}

/// The term of a single [`distance`], `None` for anything else.
pub(crate) fn distance_term(e: &ExprBinaryOp) -> Option<&str> {
    if e.op == BinaryOp::Sub { text_of(&e.rhs) } else { None }
}

fn text_of(e: &Expr) -> Option<&str> {
    match e {
        Expr::Value(Value::String(text)) => Some(text),
        _ => None,
    }
}
