//! Building Toasty filter expressions from names at runtime.
//!
//! This is the untyped twin of `Model::fields()`: Rust users write
//! `Post::fields().author_id().eq(1)` and convert it with `.into()`, hosts
//! without Rust structs build the identical `stmt::Expr` through these calls.

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{self, Expr, Path, Query, Value};

use crate::{Error, meta::Meta};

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
            "ge" | "gte" => Op::Ge,
            "lt" => Op::Lt,
            "le" | "lte" => Op::Le,
            other => return Err(Error::new(format!("unknown operator `{other}`"))),
        })
    }
}

/// The end of a path: the model it lands on and, for a column, its type.
#[derive(Debug, Clone)]
pub struct Target {
    pub model: ModelId,
    pub column: Option<stmt::Type>,

    /// The path ends on a has-many relation.
    pub many: bool,

    /// The path's last field, seen from the model that has it.
    pub leaf: Path,

    /// The relations the path leads through.
    hops: Vec<Hop>,
}

/// A step over a relation, and which rows count as related.
#[derive(Debug, Clone)]
struct Hop {
    path: Path,
    target: ModelId,
    rows: Expr,
}

impl Target {
    /// Whether a relation on the way has a filter of its own.
    pub fn filtered(&self) -> bool {
        self.hops.iter().any(|h| h.rows != always())
    }

    /// A related row at the end of the path matches `filter`, which reads
    /// that row's model (for a column: the model that has it).
    pub fn reaches(&self, filter: Expr) -> Expr {
        self.hops
            .iter()
            .rev()
            .fold(filter, |filter, hop| any(hop.path.clone(), hop.target, and(vec![hop.rows.clone(), filter])))
    }

    /// The column is not null; false where no related row is found. Toasty
    /// folds null checks over a relation's path to a constant, so this asks
    /// for the row.
    pub fn is_not_null(&self) -> Expr {
        self.reaches(if self.column.is_some() { is_not_null(self.leaf.clone()) } else { always() })
    }
}

/// Resolves `["author", "name"]` on `post` to a Toasty path.
pub fn path(meta: &Meta, model: ModelId, segments: &[&str]) -> Result<(Path, Target), Error> {
    let mut out: Option<Path> = None;
    let mut target = Target { model, column: None, many: false, leaf: Path::model(model), hops: vec![] };
    for (i, segment) in segments.iter().enumerate() {
        let m = meta.model(target.model);
        let step = if let Some(c) = m.column(segment) {
            if i + 1 != segments.len() {
                return Err(Error::new(format!("`{segment}` on `{}` is a column, it has no fields", m.name)));
            }

            target.column = Some(c.ty.clone());
            Path::field(target.model, c.index)
        } else if let Some(r) = m.relation(segment) {
            let step = Path::field(target.model, r.index);
            target.many = r.many;
            target.model = r.target;
            target.hops.push(Hop { path: step.clone(), target: r.target, rows: r.rows() });
            step
        } else {
            return Err(Error::new(format!("unknown field `{segment}` on `{}`", m.name)));
        };

        match &mut out {
            None => out = Some(step.clone()),
            Some(p) => p.chain(&step),
        }

        target.leaf = step;
    }

    let path = out.ok_or_else(|| Error::new("empty path"))?;
    Ok((path, target))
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
    if values.is_empty() {
        return Expr::Value(Value::Bool(false));
    }

    Expr::in_list(path.into_stmt(), Expr::Value(Value::List(values)))
}

pub fn not_in_list(path: Path, values: Vec<Value>) -> Expr {
    if values.is_empty() {
        return Expr::Value(Value::Bool(true));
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

/// No row of a has-many relation matches `filter`.
pub fn none(path: Path, target: ModelId, filter: Expr) -> Expr {
    Expr::not(any(path, target, filter))
}

/// Every row of a has-many relation matches `filter`.
pub fn all(path: Path, target: ModelId, filter: Expr) -> Expr {
    none(path, target, Expr::not(filter))
}

pub fn and(operands: Vec<Expr>) -> Expr {
    let operands: Vec<Expr> = operands.into_iter().filter(|e| !matches!(e, Expr::Value(Value::Bool(true)))).collect();
    if operands.iter().any(|e| matches!(e, Expr::Value(Value::Bool(false)))) {
        return Expr::Value(Value::Bool(false));
    }

    match operands.len() {
        0 => Expr::Value(Value::Bool(true)),
        1 => operands.into_iter().next().unwrap(),
        _ => Expr::and_from_vec(operands),
    }
}

pub fn or(operands: Vec<Expr>) -> Expr {
    let operands: Vec<Expr> = operands.into_iter().filter(|e| !matches!(e, Expr::Value(Value::Bool(false)))).collect();
    if operands.iter().any(|e| matches!(e, Expr::Value(Value::Bool(true)))) {
        return Expr::Value(Value::Bool(true));
    }

    match operands.len() {
        0 => Expr::Value(Value::Bool(false)),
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
