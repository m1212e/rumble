//! Filters: building Toasty expressions, and fitting them to what Toasty can
//! run.

use std::collections::HashSet;

use toasty_core::Schema;
use toasty_core::schema::app::ModelId;
use toasty_core::schema::mapping;
use toasty_core::stmt::visit::{self, Visit};
use toasty_core::stmt::visit_mut::{self, VisitMut};
use toasty_core::stmt::{self, Expr, ExprColumn, ExprReference, Path, PathRoot, Query, Value};

use crate::plan::{Part, column_in};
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

/// Rewrites what Toasty 0.12 can't run. Delete each once it can:
///
/// - Null checks over a relation's path (`author.email IS NULL`), which it
///   folds to a constant, ask for the related row: null means there is none
///   with a value. So do conditions on the embedded values of one.
/// - A list of composite keys becomes one comparison after another.
/// - The variant of an enum with data, null checks inside of an embedded
///   struct and, outside of comparisons, the values in an optional one become
///   their columns.
pub(crate) fn fit_for_toasty(meta: &Meta, schema: &Schema, statement: &mut stmt::Statement) {
    Fitting { meta, schema, models: vec![] }.visit_stmt_mut(statement);
}

/// [`fit_for_toasty`] for a filter of `model`, which the host puts into a
/// statement of its own.
pub(crate) fn filter_for_toasty(meta: &Meta, schema: &Schema, model: ModelId, mut filter: Expr) -> Expr {
    Fitting { meta, schema, models: vec![Some(model)] }.visit_expr_mut(&mut filter);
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

/// [`steps`], which may lead into the data of a variant: that is
/// `[1 + variant, field]` of its enum.
pub(crate) fn value_steps(e: &Expr) -> Option<(usize, Vec<usize>)> {
    let Expr::Project(p) = e else { return steps(e) };
    let Expr::Variant(v) = p.base.as_ref() else { return steps(e) };
    let (nesting, to_enum) = value_steps(&v.base)?;
    Some((nesting, [&to_enum[..], &[1 + v.variant.index], p.projection.as_slice()].concat()))
}

/// The type of an enum with data that a filter of `model` compares as a whole.
/// Toasty 0.12 gets that wrong: `contact != Contact::None` holds for every row.
pub(crate) fn whole_enum(meta: &Meta, model: ModelId, filter: &Expr) -> Option<String> {
    let mut search = WholeEnum { meta, models: vec![Some(model)], found: None };
    search.visit_expr(filter);
    search.found
}

struct WholeEnum<'a> {
    meta: &'a Meta,

    /// The models of the queries around an expression, innermost last.
    models: Vec<Option<ModelId>>,

    found: Option<String>,
}

impl WholeEnum<'_> {
    fn check(&mut self, compared: &Expr) {
        self.found = self.found.take().or_else(|| self.enum_at(compared));
    }

    fn enum_at(&self, e: &Expr) -> Option<String> {
        let (nesting, steps) = value_steps(e)?;
        let model = self.models[self.models.len().checked_sub(nesting + 1)?]?;
        let (relations, column) = self.meta.split_path(model, &steps);
        let owner = relations.last().map_or(model, |r| r.target);
        let (index, inside) = column.split_first()?;
        let column = self.meta.model(owner).column_by_index(*index)?;
        self.meta.enum_with_data(column, inside).map(Into::into)
    }
}

impl Visit for WholeEnum<'_> {
    fn visit_stmt_query(&mut self, query: &Query) {
        self.models.push(query.body.as_select().and_then(|s| s.source.model_id()));
        visit::visit_stmt_query(self, query);
        self.models.pop();
    }

    fn visit_expr_binary_op(&mut self, e: &stmt::ExprBinaryOp) {
        self.check(&e.lhs);
        self.check(&e.rhs);
        visit::visit_expr_binary_op(self, e);
    }

    fn visit_expr_in_list(&mut self, e: &stmt::ExprInList) {
        self.check(&e.expr);
        visit::visit_expr_in_list(self, e);
    }
}

/// Adds the models whose rows decide what `filter`, a condition on rows of
/// `model`, matches: those its paths lead through and its subqueries read.
pub(crate) fn models_read(meta: &Meta, model: ModelId, filter: &Expr, into: &mut HashSet<ModelId>) {
    ModelsRead { meta, models: vec![Some(model)], found: into }.visit_expr(filter);
}

struct ModelsRead<'a> {
    meta: &'a Meta,

    /// The models of the queries around an expression, innermost last.
    models: Vec<Option<ModelId>>,

    found: &'a mut HashSet<ModelId>,
}

impl ModelsRead<'_> {
    fn follow(&mut self, e: &Expr) -> Option<()> {
        let (nesting, steps) = value_steps(e)?;
        let model = self.models[self.models.len().checked_sub(nesting + 1)?]?;
        let (relations, _) = self.meta.split_path(model, &steps);
        self.found.extend(relations.iter().map(|r| r.target));
        Some(())
    }
}

impl Visit for ModelsRead<'_> {
    fn visit_stmt_query(&mut self, query: &Query) {
        let model = query.body.as_select().and_then(|s| s.source.model_id());
        self.found.extend(model);
        self.models.push(model);
        visit::visit_stmt_query(self, query);
        self.models.pop();
    }

    fn visit_expr(&mut self, e: &Expr) {
        self.follow(e);
        visit::visit_expr(self, e);
    }
}

/// The value of an expression without columns. Embedded values come as
/// records of expressions: `Email("a@b.c")` is `["a@b.c"]`.
pub(crate) fn constant(e: &Expr) -> Option<Value> {
    let values = |items: &[Expr]| items.iter().map(constant).collect::<Option<Vec<_>>>();
    match e {
        Expr::Value(value) => Some(value.clone()),
        Expr::Record(record) => values(&record.fields).map(|v| Value::Record(stmt::ValueRecord::from_vec(v))),
        Expr::List(list) => values(&list.items).map(Value::List),
        _ => None,
    }
}

struct Fitting<'a> {
    meta: &'a Meta,
    schema: &'a Schema,

    /// The models of the queries around an expression, innermost last.
    models: Vec<Option<ModelId>>,
}

impl Fitting<'_> {
    fn within(&mut self, model: Option<ModelId>, visit: impl FnOnce(&mut Self)) {
        self.models.push(model);
        visit(self);
        self.models.pop();
    }

    /// The model of the query `nesting` levels further out.
    fn model(&self, nesting: usize) -> Option<ModelId> {
        self.models[self.models.len().checked_sub(nesting + 1)?]
    }

    /// The column of a value that is only there for some rows, and what makes
    /// it so; `None` when `e` is anything else.
    fn optional_column(&self, e: &Expr) -> Option<(Optional, Expr)> {
        let (field, inside, nesting) = self.embedded(e)?;
        let why = optional(field, &inside)?;
        Some((why, column(field, &inside, Part::Value, nesting)?))
    }

    /// The column that is null when a value inside of a field is; `None` when
    /// `e` is anything else.
    fn presence_column(&self, e: &Expr) -> Option<Expr> {
        let (field, inside, nesting) = self.embedded(e)?;
        column(field, &inside, Part::Presence, nesting)
    }

    /// A path into a field: the field, the way from there, and how many
    /// queries further out it is.
    fn embedded(&self, e: &Expr) -> Option<(&mapping::Field, Vec<usize>, usize)> {
        let Expr::Project(p) = e else { return None };
        let (nesting, steps) = projected_steps(p)?;
        let (index, inside) = steps.split_first()?;
        Some((&self.schema.mapping_for(self.model(nesting)?).fields[*index], inside.to_vec(), nesting))
    }

    /// `variant = 'mail'` as a list check of the column: Toasty expects a field
    /// in an equality of a subquery over a relation, and leaves lists alone.
    fn equal_in_enum(&self, e: &Expr) -> Option<Expr> {
        let Expr::BinaryOp(b) = e else { return None };
        let Some((Optional::Enum, column)) = self.optional_column(&b.lhs) else { return None };
        let same = Expr::in_list(column, Expr::Value(Value::List(vec![constant(&b.rhs)?])));
        match b.op {
            stmt::BinaryOp::Eq => Some(same),
            stmt::BinaryOp::Ne => Some(Expr::not(same)),
            _ => None,
        }
    }

    /// Toasty compares the values in an optional struct itself, and converts
    /// the other side to how the column stores them.
    fn visit_compared(&mut self, e: &mut Expr) {
        if !matches!(self.optional_column(e), Some((Optional::Struct, _))) {
            self.visit_expr_mut(e);
        }
    }

    /// The related row has a value at the end of the path; `None` when `e`
    /// is not a path over single relations to a column.
    fn has_value(&self, e: &Expr) -> Option<Expr> {
        self.related(e, 1, Expr::is_not_null)
    }

    /// A condition on an embedded value of a related row, asked of that row.
    fn embedded_of_related(&self, e: &Expr) -> Option<Expr> {
        match e {
            Expr::BinaryOp(b) => self.related(&b.lhs, 2, |lhs| Expr::binary_op(lhs, b.op, (*b.rhs).clone())),
            Expr::InList(i) => self.related(&i.expr, 2, |e| Expr::in_list(e, (*i.list).clone())),
            Expr::Like(l) => {
                self.related(&l.expr, 2, |e| Expr::Like(stmt::ExprLike { expr: Box::new(e), ..l.clone() }))
            }
            Expr::StartsWith(s) => {
                self.related(&s.expr, 2, |e| Expr::StartsWith(stmt::ExprStartsWith { expr: Box::new(e), ..s.clone() }))
            }
            _ => None,
        }
    }

    /// The related row `e` leads to matches `condition` on the column there;
    /// `None` when `e` is not a path over single relations, or shorter than
    /// `steps` from that row on.
    fn related(&self, e: &Expr, steps_there: usize, condition: impl FnOnce(Expr) -> Expr) -> Option<Expr> {
        let Expr::Project(p) = e else { return None };
        let (nesting, steps) = projected_steps(p)?;
        let mut model = self.model(nesting)?;
        let (relations, column) = self.meta.split_path(model, &steps);
        if relations.is_empty() || column.len() < steps_there || relations.iter().any(|r| r.many) {
            return None;
        }

        let mut hops = Vec::new();
        for r in relations {
            hops.push((Path::field(model, r.index).into_stmt(), r.target));
            model = r.target;
        }

        let column = Path { root: PathRoot::Model(model), projection: column.into() };

        // the path starts at the query the check refers to
        hops.first_mut()?.0 = p.base.as_ref().clone();

        Some(hops.into_iter().rev().fold(condition(column.into_stmt()), |filter, (relation, target)| {
            let mut query = Query::new_select(target, filter);
            query.single = false;
            Expr::in_subquery(relation, query)
        }))
    }
}

impl VisitMut for Fitting<'_> {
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
        if let Some(each) = each_record(e) {
            *e = each;
        }

        if let Expr::IsNull(n) = e
            && let Some(has_value) = self.has_value(&n.expr)
        {
            *e = if n.negated { has_value } else { Expr::not(has_value) };
            // the value may be an embedded one
            return visit_mut::visit_expr_mut(self, e);
        }

        if let Some(related) = self.embedded_of_related(e) {
            *e = related;
            return visit_mut::visit_expr_mut(self, e);
        }

        if let Expr::IsNull(n) = e
            && let Some(column) = self.presence_column(&n.expr)
        {
            *n.expr = column;
            return;
        }

        if let Some(replacement) = self.equal_in_enum(e).or_else(|| Some(self.optional_column(e)?.1)) {
            *e = replacement;
            return;
        }

        visit_mut::visit_expr_mut(self, e);
    }

    fn visit_expr_binary_op_mut(&mut self, e: &mut stmt::ExprBinaryOp) {
        self.visit_compared(&mut e.lhs);
        self.visit_compared(&mut e.rhs);
    }

    fn visit_expr_in_list_mut(&mut self, e: &mut stmt::ExprInList) {
        self.visit_compared(&mut e.expr);
        self.visit_expr_mut(&mut e.list);
    }
}

/// `(a, b) IN ((1, 2), (3, 4))` as `a = 1 AND b = 2 OR a = 3 AND b = 4`.
fn each_record(e: &Expr) -> Option<Expr> {
    let Expr::InList(i) = e else { return None };
    let Expr::Record(columns) = i.expr.as_ref() else { return None };
    let Expr::Value(Value::List(records)) = i.list.as_ref() else { return None };

    let equal = |record: &Value| {
        let Value::Record(values) = record else { return never() };
        let pairs = columns.fields.iter().zip(&values.fields);
        and(pairs.map(|(column, value)| Expr::eq(column.clone(), value.clone())).collect())
    };

    Some(or(records.iter().map(equal).collect()))
}

fn column(field: &mapping::Field, inside: &[usize], part: Part, nesting: usize) -> Option<Expr> {
    let column = column_in(field, inside, part)?.index;
    Some(Expr::column(ExprColumn { nesting, table: 0, column }))
}

/// What makes a value inside of a field optional.
enum Optional {
    Struct,
    Enum,
}

/// The first optional struct or enum on the way of `steps` into a field.
fn optional(field: &mapping::Field, steps: &[usize]) -> Option<Optional> {
    match (field, steps) {
        (mapping::Field::Enum(_), [_, ..]) => Some(Optional::Enum),
        (mapping::Field::Struct(s), [_, ..]) if s.presence.is_some() => Some(Optional::Struct),
        (mapping::Field::Struct(s), [step, inside @ ..]) => optional(s.fields.get(*step)?, inside),
        _ => None,
    }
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
/// rows without an owner, and `NOT` leaves a null as it is. `e` reads rows of
/// `model`.
pub(crate) fn null_as_false(meta: &Meta, model: ModelId, e: Expr) -> Expr {
    known_to_be(true, e, &|e| never_null(meta, model, e))
}

/// True where `e` is `answer`, false where it is the other one or null. Asks
/// the comparisons one by one, as Toasty 0.12 writes `a AND b IS NOT NULL`
/// without parentheses, and their columns: it adds conditions to comparisons
/// with an optional embedded value, which are then never null.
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
/// null; `None` for any other expression.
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
        Value::List(items) => !items.iter().any(Value::is_null),
        _ => true,
    };

    (known && steps(column).is_some()).then(|| vec![Expr::is_not_null((**column).clone())])
}

/// Null checks, and what is asked of related rows: there is one or not. A path
/// into an embedded struct stays on the row, and may be null.
fn never_null(meta: &Meta, model: ModelId, e: &Expr) -> bool {
    let is_related = |p: &stmt::ExprProject| {
        projected_steps(p).is_some_and(|(_, steps)| meta.model(model).relation_by_index(steps[0]).is_some())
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
    use super::*;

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
            column => row[steps(column).unwrap().1[0]],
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
