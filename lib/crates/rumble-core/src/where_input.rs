//! The `where` argument of generated fields, turned into Toasty filters.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_graphql::Value as Gql;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Path, Value};

use crate::Error;
use crate::abilities::{ColumnAccess, Resolved};
use crate::filter::{self, Op};
use crate::meta::{ColumnMeta, EmbeddedMeta, Meta, RelationMeta, ScalarKind};

/// Restricts client filters to what the caller may read: masking hides
/// values after a query ran, but a filter or sort runs on the real values.
///
/// - a column condition only holds on rows exposing the column
/// - a relation condition only sees related rows the caller may read, and
///   needs the columns the relation joins on to be exposed
pub struct Guard {
    pub abilities: HashMap<ModelId, Arc<Resolved>>,

    /// Columns hidden from an AI caller: filtering or sorting by them is
    /// refused, not just matched against nothing, so the caller learns why.
    pub hidden: HashMap<ModelId, Vec<usize>>,
}

impl Guard {
    /// An error if `index` of `model` is hidden from this caller.
    pub fn usable(&self, model: ModelId, meta: &Meta, index: usize, what: &str) -> Result<(), Error> {
        if self.hidden.get(&model).is_some_and(|h| h.contains(&index)) {
            let m = meta.model(model);
            let name = m.column_by_index(index).map(|c| c.name.as_str()).unwrap_or("?");

            return Err(Error::forbidden(format!(
                "cannot {what} by `{name}` of `{}`: it is hidden from AI callers",
                m.name
            )));
        }

        Ok(())
    }

    fn ability(&self, model: ModelId) -> Option<&Resolved> {
        self.abilities.get(&model).map(|a| &**a)
    }

    /// Rows of `model` the caller may read.
    pub fn read_filter(&self, model: ModelId) -> Expr {
        self.ability(model).map(|a| a.filter.clone()).unwrap_or_else(filter::never)
    }

    /// Rows of `model` exposing column `index`.
    pub fn visible(&self, model: ModelId, index: usize) -> Expr {
        match self.ability(model) {
            None => filter::never(),
            Some(a) => visible(a, index),
        }
    }

    fn visible_all(&self, model: ModelId, fields: &[usize]) -> Expr {
        self.ability(model).map(|a| visible_all(a, fields)).unwrap_or_else(filter::never)
    }
}

/// Rows exposing column `index` under a resolved ability.
pub fn visible(ability: &Resolved, index: usize) -> Expr {
    match &ability.columns {
        ColumnAccess::All => filter::always(),
        ColumnAccess::Masked(mask) => {
            if mask.guaranteed[index] {
                return filter::always();
            }

            filter::or(mask.groups.iter().filter(|(_, cols)| cols.contains(&index)).map(|(f, _)| f.clone()).collect())
        }
    }
}

/// Rows exposing all of `fields`. Related rows only belong to a row if they
/// expose the columns the relation joins on.
pub(crate) fn visible_all(ability: &Resolved, fields: &[usize]) -> Expr {
    filter::and(fields.iter().map(|f| visible(ability, *f)).collect())
}

/// The models a where input reaches, so their abilities can be resolved first.
pub fn models_used(meta: &Meta, model: ModelId, input: &Gql, out: &mut HashSet<ModelId>) {
    out.insert(model);

    let Gql::Object(fields) = input else { return };
    let m = meta.model(model);
    for (key, value) in fields {
        match key.as_str() {
            "AND" | "OR" => {
                if let Gql::List(items) = value {
                    for i in items {
                        models_used(meta, model, i, out);
                    }
                }
            }
            "NOT" => models_used(meta, model, value, out),
            k => {
                if let Some(r) = m.relation(k) {
                    models_used(meta, r.target, value, out);
                }
            }
        }
    }
}

/// The filter of a client's `where`, restricted by `guard`.
pub fn to_guarded_expr(meta: &Meta, model: ModelId, input: &Gql, guard: &Guard) -> Result<Expr, Error> {
    guarded(meta, model, input, guard, false)
}

/// [`to_guarded_expr`], `negated` inside of a `NOT`.
fn guarded(meta: &Meta, model: ModelId, input: &Gql, guard: &Guard, negated: bool) -> Result<Expr, Error> {
    let Gql::Object(fields) = input else {
        return Ok(filter::always());
    };

    let m = meta.model(model);
    let mut operands = Vec::new();
    for (key, value) in fields {
        if matches!(value, Gql::Null) {
            continue;
        }

        let key = key.as_str();
        match key {
            "AND" => operands.push(filter::and(list(value, |v| guarded(meta, model, v, guard, negated))?)),
            "OR" => operands.push(filter::or(list(value, |v| guarded(meta, model, v, guard, negated))?)),
            "NOT" => operands.push(filter::not(guarded(meta, model, value, guard, true)?)),
            _ => {
                let (visible, condition) = if let Some(column) = m.column(key) {
                    guard.usable(model, meta, column.index, "filter")?;

                    let path = column.path(model);
                    (guard.visible(model, column.index), column_filter(meta, &path, column, value)?)
                } else if let Some(r) = m.relation(key) {
                    (guard.visible_all(model, &r.source_fields), related(meta, model, r, value, guard)?)
                } else {
                    return Err(Error::new(format!("unknown field `{key}` in the where argument of `{}`", m.name)));
                };

                // a null here would survive the `NOT` for some of the hidden
                // values and not for others, which tells them apart
                let visible = if negated { filter::null_as_false(meta, model, visible) } else { visible };
                operands.push(filter::and(vec![visible, condition]));
            }
        }
    }

    Ok(filter::and(operands))
}

/// A related row the caller may read matches `input`.
fn related(meta: &Meta, model: ModelId, r: &RelationMeta, input: &Gql, guard: &Guard) -> Result<Expr, Error> {
    let filter = filter::and(vec![
        to_guarded_expr(meta, r.target, input, guard)?,
        guard.read_filter(r.target),
        guard.visible_all(r.target, &r.target_fields),
        r.rows(),
    ]);

    Ok(filter::any(Path::field(model, r.index), r.target, filter))
}

fn list(value: &Gql, f: impl Fn(&Gql) -> Result<Expr, Error>) -> Result<Vec<Expr>, Error> {
    match value {
        Gql::List(items) => items.iter().map(f).collect(),
        other => Ok(vec![f(other)?]),
    }
}

fn operand(meta: &Meta, c: &ColumnMeta, value: &Gql) -> Result<Value, Error> {
    let json = value.clone().into_json().map_err(|e| Error::new(e.to_string()))?;
    c.client_operand(meta, json)
}

fn list_operand(meta: &Meta, c: &ColumnMeta, value: &Gql) -> Result<Vec<Value>, Error> {
    match value {
        Gql::List(items) => items.iter().map(|v| operand(meta, c, v)).collect(),
        other => Ok(vec![operand(meta, c, other)?]),
    }
}

fn string(value: &Gql) -> Result<String, Error> {
    match value {
        Gql::String(s) => Ok(s.clone()),
        other => Err(Error::new(format!("expected a string pattern, got {other}"))),
    }
}

/// The array column holds the elements of `value`, as many as it has.
/// (Toasty 0.12 reads lists inside `IN` as records, so `in` on array columns
/// compares this way instead of by equality.)
fn same_elements(path: Path, value: Value) -> Expr {
    let len = match &value {
        Value::List(items) => items.len() as i64,
        _ => 1,
    };

    filter::and(vec![
        Expr::array_is_superset(path.clone().into_stmt(), value.clone()),
        Expr::array_is_superset(value, path.clone().into_stmt()),
        Expr::eq(Expr::array_length(path.into_stmt()), Value::I64(len)),
    ])
}

/// A column's operator object, e.g. `{ eq: 1 }` or `{ in: [1, 2], NOT: {...} }`.
/// A bare value is shorthand for `eq`.
pub fn column_filter(meta: &Meta, path: &Path, c: &ColumnMeta, value: &Gql) -> Result<Expr, Error> {
    field_filter(meta, path, None, c, value)
}

/// [`column_filter`] of a column, or of a field of an embedded struct. `outer`
/// is the innermost struct around it that may be null.
fn field_filter(meta: &Meta, path: &Path, outer: Option<&Path>, c: &ColumnMeta, value: &Gql) -> Result<Expr, Error> {
    if let ScalarKind::Embedded(i) = c.kind {
        let nullable = if c.nullable { Some(path) } else { outer };
        return embedded_filter(meta, path, nullable, &meta.embedded[i], value);
    }

    let one = |v: &Gql| operand(meta, c, v);
    let Gql::Object(ops) = value else {
        return Ok(filter::compare(path.clone(), Op::Eq, one(value)?));
    };

    let mut operands = Vec::new();
    for (op, arg) in ops {
        if matches!(arg, Gql::Null) {
            continue;
        }

        let p = || path.clone();
        operands.push(match op.as_str() {
            "eq" | "ne" | "gt" | "gte" | "lt" | "lte" => filter::compare(p(), Op::parse(op.as_str())?, one(arg)?),
            "in" if c.list => {
                filter::or(list_operand(meta, c, arg)?.into_iter().map(|v| same_elements(p(), v)).collect())
            }
            "notIn" if c.list => filter::and(
                list_operand(meta, c, arg)?.into_iter().map(|v| filter::not(same_elements(p(), v))).collect(),
            ),
            "in" => filter::in_list(p(), list_operand(meta, c, arg)?),
            "notIn" => filter::not_in_list(p(), list_operand(meta, c, arg)?),
            // array columns
            "arrayContains" => Expr::array_is_superset(p().into_stmt(), one(arg)?),
            "arrayContained" => Expr::array_is_superset(one(arg)?, p().into_stmt()),
            "arrayOverlaps" => Expr::array_intersects(p().into_stmt(), one(arg)?),
            "like" => filter::like(p(), string(arg)?),
            "ilike" => filter::ilike(p(), string(arg)?),
            "notLike" => filter::not(filter::like(p(), string(arg)?)),
            "notIlike" => filter::not(filter::ilike(p(), string(arg)?)),
            "isNull" => match arg {
                Gql::Boolean(false) => filter::is_not_null(p()),
                _ => filter::is_null(p()),
            },
            "isNotNull" => match arg {
                Gql::Boolean(false) => filter::is_null(p()),
                _ => filter::is_not_null(p()),
            },
            "AND" => filter::and(list(arg, |v| column_filter(meta, path, c, v))?),
            "OR" => filter::or(list(arg, |v| column_filter(meta, path, c, v))?),
            "NOT" => filter::not(column_filter(meta, path, c, arg)?),
            other => return Err(Error::new(format!("unknown filter operator `{other}`"))),
        });
    }

    Ok(filter::and(operands))
}

/// Conditions on the fields of an embedded struct, or on the variant of an
/// enum with data. `nullable` is the path whose null means there is none.
fn embedded_filter(
    meta: &Meta,
    path: &Path,
    nullable: Option<&Path>,
    embedded: &EmbeddedMeta,
    value: &Gql,
) -> Result<Expr, Error> {
    let nested = |v: &Gql| embedded_filter(meta, path, nullable, embedded, v);
    let is_null = || nullable.map_or_else(filter::never, |path| filter::is_null(path.clone()));
    let Gql::Object(fields) = value else {
        return Err(Error::new(format!("expected conditions on the fields of `{}`, got {value}", embedded.name)));
    };

    let mut operands = Vec::new();
    for (key, value) in fields {
        operands.push(match (key.as_str(), value) {
            (_, Gql::Null) => continue,
            ("AND", _) => filter::and(list(value, nested)?),
            ("OR", _) => filter::or(list(value, nested)?),
            ("NOT", _) => filter::not(nested(value)?),
            ("isNull", Gql::Boolean(false)) | ("isNotNull", Gql::Boolean(true)) => filter::not(is_null()),
            ("isNull" | "isNotNull", _) => is_null(),
            (name, _) => {
                let field = embedded.filterable().iter().find(|f| f.name == name);
                let field = field
                    .ok_or_else(|| Error::new(format!("unknown field `{name}` in a filter of `{}`", embedded.name)))?;

                field_filter(meta, &field.path_from(path.clone()), nullable, field, value)?
            }
        });
    }

    Ok(filter::and(operands))
}
