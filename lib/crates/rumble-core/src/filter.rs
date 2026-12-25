//! Building Toasty filter expressions from names at runtime.
//!
//! This is the untyped twin of `Model::fields()`: Rust users write
//! `Post::fields().author_id().eq(1)` and convert it with `.into()`, hosts
//! without Rust structs build the identical `stmt::Expr` through these calls.

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::visit_mut::{self, VisitMut};
use toasty_core::stmt::{self, Expr, ExprReference, Path, Query, Value};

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

/// Rewrites null checks over a relation's path (`author.email IS NULL`),
/// which Toasty 0.12 folds to a constant, to ask for the related row: null
/// means there is none with a value. Delete once Toasty reads them.
pub(crate) fn ask_for_null_rows(meta: &Meta, statement: &mut stmt::Statement) {
    NullChecks { meta, models: vec![] }.visit_stmt_mut(statement);
}

/// [`ask_for_null_rows`] for a filter of `model`, which the host puts into a
/// statement of its own.
pub(crate) fn ask_for_null_rows_in(meta: &Meta, model: ModelId, mut filter: Expr) -> Expr {
    NullChecks { meta, models: vec![Some(model)] }.visit_expr_mut(&mut filter);
    filter
}

/// The fields `e` leads through, `post.author.name` as the index of `author`
/// and that of `name`, and how many queries further out the path starts.
pub(crate) fn steps(e: &Expr) -> Option<(usize, Vec<usize>)> {
    match e {
        Expr::Reference(ExprReference::Field { nesting, index }) => Some((*nesting, vec![*index])),
        Expr::Project(p) => projected_steps(p),
        _ => None,
    }
}

/// [`steps`] of a path that goes further than one field.
pub(crate) fn projected_steps(p: &stmt::ExprProject) -> Option<(usize, Vec<usize>)> {
    let Expr::Reference(ExprReference::Field { nesting, index }) = p.base.as_ref() else { return None };
    Some((*nesting, [&[*index], p.projection.as_slice()].concat()))
}

struct NullChecks<'a> {
    meta: &'a Meta,

    /// The models of the queries around an expression, innermost last.
    models: Vec<Option<ModelId>>,
}

impl NullChecks<'_> {
    fn within(&mut self, model: Option<ModelId>, visit: impl FnOnce(&mut Self)) {
        self.models.push(model);
        visit(self);
        self.models.pop();
    }

    /// The related row has a value at the end of the path; `None` when `e`
    /// is not a path over single relations to a column.
    fn has_value(&self, e: &Expr) -> Option<Expr> {
        let Expr::Project(p) = e else { return None };
        let (nesting, steps) = projected_steps(p)?;
        let depth = self.models.len().checked_sub(nesting + 1)?;
        let mut model = self.models[depth]?;
        let (column, relations) = steps.split_last()?;

        let mut hops = Vec::new();
        for step in relations {
            let r = self.meta.model(model).relation_by_index(*step).filter(|r| !r.many)?;
            hops.push((Path::field(model, *step).into_stmt(), r.target));
            model = r.target;
        }

        self.meta.model(model).column_by_index(*column)?;

        // the path starts at the query the check refers to
        hops.first_mut()?.0 = p.base.as_ref().clone();

        Some(hops.into_iter().rev().fold(is_not_null(Path::field(model, *column)), |filter, (relation, target)| {
            let mut query = Query::new_select(target, filter);
            query.single = false;
            Expr::in_subquery(relation, query)
        }))
    }
}

impl VisitMut for NullChecks<'_> {
    fn visit_stmt_query_mut(&mut self, query: &mut Query) {
        let model = query.body.as_select().and_then(|s| s.source.model_id());
        self.within(model, |v| visit_mut::visit_stmt_query_mut(v, query));
    }

    fn visit_stmt_delete_mut(&mut self, delete: &mut stmt::Delete) {
        let model = delete.from.model_id();
        self.within(model, |v| visit_mut::visit_stmt_delete_mut(v, delete));
    }

    fn visit_stmt_update_mut(&mut self, update: &mut stmt::Update) {
        let model = update.target.model_id();
        self.within(model, |v| visit_mut::visit_stmt_update_mut(v, update));
    }

    fn visit_expr_mut(&mut self, e: &mut Expr) {
        if let Expr::IsNull(n) = e
            && let Some(has_value) = self.has_value(&n.expr)
        {
            *e = if n.negated { has_value } else { Expr::not(has_value) };
            return;
        }

        visit_mut::visit_expr_mut(self, e);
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

/// No row of a has-many relation matches `filter`.
pub fn none(path: Path, target: ModelId, filter: Expr) -> Expr {
    Expr::not(any(path, target, filter))
}

/// Every row of a has-many relation matches `filter`.
pub fn all(path: Path, target: ModelId, filter: Expr) -> Expr {
    none(path, target, Expr::not(filter))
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

/// `e`, false instead of null: SQL answers `owner_id = 'u1'` with null on
/// rows without an owner, and `NOT` leaves a null as it is.
pub(crate) fn null_as_false(e: Expr) -> Expr {
    known_to_be(true, e)
}

/// True where `e` is `answer`, false where it is the other one or null. Asks
/// the comparisons one by one, as Toasty 0.12 writes `a AND b IS NOT NULL`
/// without parentheses.
fn known_to_be(answer: bool, e: Expr) -> Expr {
    let each = |operands: Vec<Expr>| operands.into_iter().map(|o| known_to_be(answer, o)).collect();
    let answered = |e: Expr| if answer { e } else { not(e) };

    match e {
        Expr::Value(Value::Bool(b)) => Expr::Value(Value::Bool(b == answer)),
        Expr::Not(n) => known_to_be(!answer, *n.expr),
        Expr::And(e) if answer => and(each(e.operands)),
        Expr::And(e) => or(each(e.operands)),
        Expr::Or(e) if answer => or(each(e.operands)),
        Expr::Or(e) => and(each(e.operands)),
        e if never_null(&e) => answered(e),
        e => and(vec![Expr::is_not_null(e.clone()), answered(e)]),
    }
}

/// Null checks, and what is asked of related rows: there is one or not.
fn never_null(e: &Expr) -> bool {
    match e {
        Expr::IsNull(_) | Expr::InSubquery(_) | Expr::Exists(_) => true,
        Expr::BinaryOp(b) => {
            matches!((b.lhs.as_ref(), b.rhs.as_ref()), (Expr::Project(_), Expr::Value(v)) if !v.is_null())
        }
        _ => false,
    }
}
