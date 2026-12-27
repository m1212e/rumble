//! Filters on embedded values in one form: comparisons of single columns.
//! Toasty takes whole structs, records around newtypes and checks for a
//! variant, all of which read differently in SQL once a value is null.

use toasty_core::schema::app::FieldId;
use toasty_core::stmt::ExprSet;

use super::*;
use crate::meta::{ColumnMeta, EmbeddedShape, ScalarKind};

/// Rewrites the comparisons in a filter of `model` to those of the columns
/// they are about: `home = Address { .. }` compares every field, and a
/// condition on the data of a variant asks for the variant as well.
///
/// The steps into an enum with data are `[0]` for its variant and
/// `[1 + variant, field]` for its data. Toasty has no such paths:
/// [`fit_for_toasty`] turns them into columns.
pub(crate) fn by_column(meta: &Meta, model: ModelId, mut filter: Expr) -> Expr {
    ByColumn { meta, models: vec![Some(model)] }.visit_expr_mut(&mut filter);
    filter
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

/// What a path leads to.
struct Place<'a> {
    path: Expr,
    column: &'a ColumnMeta,

    /// How many newtypes are still around the value.
    wrapped: usize,

    /// The value is part of the column of a model.
    is_part: bool,

    /// The checks for the variants whose data the path leads into.
    variants: Vec<Expr>,
}

struct ByColumn<'a> {
    meta: &'a Meta,
    models: Vec<Option<ModelId>>,
}

impl<'a> ByColumn<'a> {
    /// The value a path leads to, when it is embedded; `None` for a plain
    /// column and everything else.
    fn place(&self, e: &Expr) -> Option<Place<'a>> {
        self.lookup(e).filter(|p| p.is_part || p.column.is_embedded() || self.is_enum(p.column))
    }

    fn is_enum(&self, column: &ColumnMeta) -> bool {
        matches!(column.kind, ScalarKind::Enum(i) if !self.meta.enums[i].stored.is_empty())
    }

    fn lookup(&self, e: &Expr) -> Option<Place<'a>> {
        if let Some((nesting, steps)) = steps(e) {
            return self.column(nesting, &steps);
        }

        let Expr::Project(p) = e else { return None };
        let Expr::Variant(variant) = p.base.as_ref() else { return None };
        let (index, inside) = p.projection.as_slice().split_first()?;
        let place = self.data_of(variant, *index)?;
        inside.iter().try_fold(place, |place, step| self.step(place, *step))
    }

    /// The value `steps` lead to, over single relations at first.
    fn column(&self, nesting: usize, steps: &[usize]) -> Option<Place<'a>> {
        let model = self.models[self.models.len().checked_sub(nesting + 1)?]?;
        let (relations, column) = self.meta.split_path(model, steps);
        if relations.iter().any(|r| r.many) {
            return None;
        }

        let (index, inside) = column.split_first()?;
        let owner = relations.last().map_or(model, |r| r.target);
        let column = self.meta.model(owner).column_by_index(*index)?;
        let (first, further) = steps[..=relations.len()].split_first()?;
        let start = Expr::ref_field(nesting, FieldId { model, index: *first });
        let path = if further.is_empty() { start } else { Expr::project(start, further) };
        let place = Place { path, column, wrapped: column.wrapped, is_part: false, variants: vec![] };
        inside.iter().try_fold(place, |place, step| self.step(place, *step))
    }

    /// One step further into a value.
    fn step(&self, place: Place<'a>, step: usize) -> Option<Place<'a>> {
        let path = project(&place.path, &[step]);
        if place.wrapped > 0 {
            return (step == 0).then_some(Place { path, wrapped: place.wrapped - 1, is_part: true, ..place });
        }

        let column = match self.shape(place.column)? {
            EmbeddedShape::Struct(fields) => fields.iter().find(|f| f.index == step)?,
            EmbeddedShape::Enum { variant, .. } => (step == 0).then_some(variant)?,
        };

        Some(Place { path, column, wrapped: column.wrapped, is_part: true, ..place })
    }

    /// The field `index` of the data of a variant.
    fn data_of(&self, variant: &stmt::ExprVariant, index: usize) -> Option<Place<'a>> {
        let mut place = unwrapped(self.lookup(&variant.base)?);
        let EmbeddedShape::Enum { variants, .. } = self.shape(place.column)? else { return None };
        let (is_variant, stored) = self.variant_check(&place, variant.variant.index)?;
        let column = variants.iter().find(|v| v.stored == stored)?.fields.iter().find(|f| f.index == index)?;

        place.variants.push(is_variant);
        let path = project(&place.path, &[1 + variant.variant.index, index]);
        Some(Place { path, column, wrapped: column.wrapped, is_part: true, variants: place.variants })
    }

    /// The check that an enum has a variant, and what is stored for it.
    fn variant_check(&self, place: &Place<'a>, index: usize) -> Option<(Expr, Value)> {
        let (path, column) = match place.column.kind {
            ScalarKind::Embedded(_) => match self.shape(place.column)? {
                EmbeddedShape::Enum { variant, .. } => (project(&place.path, &[0]), variant),
                EmbeddedShape::Struct(_) => return None,
            },
            _ => (place.path.clone(), place.column),
        };

        let ScalarKind::Enum(e) = column.kind else { return None };
        let stored = self.meta.enums[e].stored.get(index)?.clone();
        Some((Expr::eq(path, Expr::Value(stored.clone())), stored))
    }

    fn shape(&self, column: &ColumnMeta) -> Option<&'a EmbeddedShape> {
        match column.kind {
            ScalarKind::Embedded(i) if !column.list => Some(&self.meta.embedded[i].shape),
            _ => None,
        }
    }

    /// `e` by its columns; `None` when it is about nothing embedded.
    fn condition(&self, e: &Expr) -> Option<Expr> {
        let (place, condition) = match e {
            Expr::BinaryOp(b) => {
                let (place, op, value) = match (self.place(&b.lhs), self.place(&b.rhs)) {
                    (Some(place), None) => (place, b.op, constant(&b.rhs)?),
                    (None, Some(place)) => (place, b.op.commute()?, constant(&b.lhs)?),
                    _ => return None,
                };

                (place.variants.clone(), self.compare(place, op, value)?)
            }
            Expr::InList(i) => {
                let place = self.place(&i.expr)?;
                let Value::List(items) = constant(&i.list)? else { return None };
                (place.variants.clone(), self.one_of(place, items)?)
            }
            Expr::IsNull(n) => {
                let place = self.place(&n.expr)?;
                let path = Box::new(unwrapped_path(&place));
                (place.variants, Expr::IsNull(stmt::ExprIsNull { expr: path, negated: n.negated }))
            }
            Expr::Like(l) => {
                let place = unwrapped(self.place(&l.expr)?);
                (place.variants, Expr::Like(stmt::ExprLike { expr: Box::new(place.path), ..l.clone() }))
            }
            Expr::StartsWith(s) => {
                let place = unwrapped(self.place(&s.expr)?);
                (place.variants, Expr::StartsWith(stmt::ExprStartsWith { expr: Box::new(place.path), ..s.clone() }))
            }
            Expr::IsVariant(v) => {
                let place = unwrapped(self.lookup(&v.expr)?);
                let (is_variant, _) = self.variant_check(&place, v.variant.index)?;
                (place.variants, is_variant)
            }
            _ => return None,
        };

        Some(and([place, vec![condition]].concat()))
    }

    fn compare(&self, place: Place<'a>, op: stmt::BinaryOp, value: Value) -> Option<Expr> {
        let value = inside(value, place.wrapped);
        let place = unwrapped(place);
        if value.is_null() {
            return match op {
                stmt::BinaryOp::Eq => Some(Expr::is_null(place.path)),
                stmt::BinaryOp::Ne => Some(Expr::is_not_null(place.path)),
                _ => Some(never()),
            };
        }

        if self.shape(place.column).is_none() {
            return Some(Expr::binary_op(place.path, op, Expr::Value(value)));
        }

        match op {
            stmt::BinaryOp::Eq => self.equals(place, value),
            stmt::BinaryOp::Ne => self.equals(place, value).map(not),
            _ => None,
        }
    }

    /// Every field of the struct or enum at `place` has the one of `value`.
    fn equals(&self, place: Place<'a>, value: Value) -> Option<Expr> {
        let mut conditions = Vec::new();
        if place.column.nullable {
            conditions.push(Expr::is_not_null(place.path.clone()));
        }

        let (fields, steps, values) = match (self.shape(place.column)?, value) {
            (EmbeddedShape::Struct(fields), Value::Record(record)) => (fields, vec![], record.fields),
            (EmbeddedShape::Enum { variants, variant }, value) => {
                let mut parts = match value {
                    Value::Record(record) => record.fields,
                    stored => vec![stored],
                };

                let stored = parts.remove(0);
                let ScalarKind::Enum(e) = variant.kind else { return None };
                let index = self.meta.enums[e].stored.iter().position(|s| *s == stored)?;
                let has_variant = Expr::eq(project(&place.path, &[0]), Expr::Value(stored.clone()));
                conditions.push(has_variant);

                match variants.iter().find(|v| v.stored == stored) {
                    Some(v) => (&v.fields, vec![1 + index], parts),
                    None => return Some(and(conditions)),
                }
            }
            _ => return None,
        };

        for field in fields {
            let path = project(&place.path, &[&steps[..], &[field.index]].concat());
            let place = Place { path, column: field, wrapped: field.wrapped, is_part: true, variants: vec![] };
            conditions.push(self.compare(place, stmt::BinaryOp::Eq, values.get(field.index)?.clone())?);
        }

        Some(and(conditions))
    }

    fn one_of(&self, place: Place<'a>, items: Vec<Value>) -> Option<Expr> {
        let wrapped = place.wrapped;
        let place = unwrapped(place);
        let items: Vec<_> = items.into_iter().map(|item| inside(item, wrapped)).collect();
        if self.shape(place.column).is_none() {
            return Some(Expr::in_list(place.path, Expr::Value(Value::List(items))));
        }

        let same = |item| {
            let place = Place { path: place.path.clone(), variants: vec![], ..place };
            self.compare(place, stmt::BinaryOp::Eq, item)
        };

        items.into_iter().map(same).collect::<Option<Vec<_>>>().map(or)
    }
}

impl VisitMut for ByColumn<'_> {
    fn visit_stmt_query_mut(&mut self, query: &mut Query) {
        let model = match &query.body {
            ExprSet::Select(select) => select.source.model_id(),
            _ => None,
        };

        self.models.push(model);
        visit_mut::visit_stmt_query_mut(self, query);
        self.models.pop();
    }

    fn visit_expr_mut(&mut self, e: &mut Expr) {
        match self.condition(e) {
            Some(condition) => *e = condition,
            None => visit_mut::visit_expr_mut(self, e),
        }
    }
}

/// `path`, `steps` further.
fn project(path: &Expr, steps: &[usize]) -> Expr {
    match path {
        Expr::Project(p) => Expr::project((*p.base).clone(), &[p.projection.as_slice(), steps].concat()[..]),
        path => Expr::project(path.clone(), steps),
    }
}

/// The value inside of the newtypes at `place`.
fn unwrapped(place: Place<'_>) -> Place<'_> {
    Place { path: unwrapped_path(&place), wrapped: 0, ..place }
}

fn unwrapped_path(place: &Place<'_>) -> Expr {
    match place.wrapped {
        0 => place.path.clone(),
        n => project(&place.path, &vec![0; n]),
    }
}

/// The value inside of `wrapped` newtypes.
fn inside(value: Value, wrapped: usize) -> Value {
    (0..wrapped).fold(value, |value, _| match value {
        Value::Record(mut record) if record.fields.len() == 1 => record.fields.remove(0),
        value => value,
    })
}
