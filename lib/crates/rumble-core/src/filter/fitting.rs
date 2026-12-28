//! Fits expressions to what Toasty can run.

use toasty_core::Schema;
use toasty_core::schema::app::ModelId;
use toasty_core::schema::mapping;
use toasty_core::stmt::visit_mut::{self, VisitMut};
use toasty_core::stmt::{self, Expr, ExprColumn, Path, PathRoot, Query, Value};

use super::paths::{FieldPath, Queries, constant, model_of};
use super::{and, never, or};
use crate::meta::Meta;
use crate::plan::{Part, column_in};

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
    Fitting { meta, schema, queries: Queries::outside() }.visit_stmt_mut(statement);
}

/// [`fit_for_toasty`] for a filter of `model`, which the host puts into a
/// statement of its own.
pub(crate) fn filter_for_toasty(meta: &Meta, schema: &Schema, model: ModelId, mut filter: Expr) -> Expr {
    Fitting { meta, schema, queries: Queries::of(model) }.visit_expr_mut(&mut filter);
    filter
}

struct Fitting<'a> {
    meta: &'a Meta,
    schema: &'a Schema,

    queries: Queries,
}

impl Fitting<'_> {
    fn within(&mut self, model: Option<ModelId>, visit: impl FnOnce(&mut Self)) {
        self.queries.enter(model);
        visit(self);
        self.queries.leave();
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
        let FieldPath { nesting, steps } = FieldPath::projected(p)?;
        let (index, inside) = steps.split_first()?;
        Some((&self.schema.mapping_for(self.queries.model(nesting)?).fields[*index], inside.to_vec(), nesting))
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
        let FieldPath { nesting, steps } = FieldPath::projected(p)?;
        let mut model = self.queries.model(nesting)?;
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
        self.within(model_of(query), |v| visit_mut::visit_stmt_query_mut(v, query));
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
