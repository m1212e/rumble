//! Building Toasty filter expressions from names at runtime.
//!
//! This is the untyped twin of `Model::fields()`: Rust users write
//! `Post::fields().author_id().eq(1)` and convert it with `.into()`, hosts
//! without Rust structs build the identical `stmt::Expr` through these calls.

use toasty_core::schema::app::{FieldTy, ModelId, Schema};
use toasty_core::stmt::{self, Expr, Path, Query, Value};

use crate::{Error, catalog::Names};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

impl Op {
    pub fn parse(op: &str) -> Result<Self, Error> {
        Ok(match op {
            "eq" => Op::Eq,
            "ne" => Op::Ne,
            "gt" => Op::Gt,
            "ge" => Op::Ge,
            "lt" => Op::Lt,
            "le" => Op::Le,
            other => return Err(Error::new(format!("unknown operator `{other}`"))),
        })
    }
}

/// Resolves `["author", "name"]` on `post` to a Toasty path.
pub fn path(
    schema: &Schema,
    names: &Names,
    model: &str,
    segments: &[&str],
) -> Result<(Path, ModelId), Error> {
    let mut current = names.model(model)?;
    let mut out: Option<Path> = None;
    for segment in segments {
        let index = names.field(current, segment)?;
        let step = Path::field(current, index);
        match &mut out {
            None => out = Some(step),
            Some(p) => p.chain(&step),
        }
        current = match &schema.model(current).fields()[index].ty {
            FieldTy::BelongsTo(bt) => bt.target,
            FieldTy::Has(has) => has.target,
            _ => current,
        };
    }
    let path = out.ok_or_else(|| Error::new("empty path"))?;
    Ok((path, current))
}

pub fn compare(path: Path, op: Op, value: Value) -> Expr {
    let lhs = path.into_stmt();
    match op {
        Op::Eq => Expr::eq(lhs, value),
        Op::Ne => Expr::ne(lhs, value),
        Op::Gt => Expr::gt(lhs, value),
        Op::Ge => Expr::binary_op(lhs, stmt::BinaryOp::Ge, value),
        Op::Lt => Expr::lt(lhs, value),
        Op::Le => Expr::binary_op(lhs, stmt::BinaryOp::Le, value),
    }
}

pub fn in_list(path: Path, values: Vec<Value>) -> Expr {
    Expr::in_list(path.into_stmt(), Expr::Value(Value::List(values)))
}

pub fn is_null(path: Path) -> Expr {
    Expr::is_null(path.into_stmt())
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
    match operands.len() {
        0 => Expr::Value(Value::Bool(true)),
        1 => operands.into_iter().next().unwrap(),
        _ => Expr::and_from_vec(operands),
    }
}

pub fn or(operands: Vec<Expr>) -> Expr {
    match operands.len() {
        0 => Expr::Value(Value::Bool(false)),
        1 => operands.into_iter().next().unwrap(),
        _ => Expr::or_from_vec(operands),
    }
}

pub fn not(expr: Expr) -> Expr {
    Expr::not(expr)
}
