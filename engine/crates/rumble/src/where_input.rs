//! The `where` argument of generated fields, turned into Toasty filters.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_graphql::Value as Gql;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Path, Query, Type};

use crate::abilities::{ColumnAccess, Resolved};

use crate::filter::{self, Op};
use crate::meta::Meta;
use crate::value::from_gql;
use crate::Error;

fn extend(prefix: Option<&Path>, model: ModelId, index: usize) -> Path {
    let step = Path::field(model, index);
    match prefix {
        None => step,
        Some(p) => {
            let mut p = p.clone();
            p.chain(&step);
            p
        }
    }
}

/// Restricts client filters to what the caller may read: masking hides
/// values after a query ran, but a filter or sort runs on the real values.
///
/// - a column condition only holds on rows exposing the column
/// - a relation condition only sees related rows the caller may read, and
///   needs the columns the relation joins on to be exposed
pub struct Guard {
    pub abilities: HashMap<ModelId, Arc<Resolved>>,
}

impl Guard {
    fn ability(&self, model: ModelId) -> Option<&Resolved> {
        self.abilities.get(&model).map(|a| &**a)
    }

    /// Rows of `model` the caller may read.
    pub fn read_filter(&self, model: ModelId) -> Expr {
        self.ability(model)
            .map(|a| a.filter.clone())
            .unwrap_or_else(filter::never)
    }

    /// Rows of `model` exposing column `index`.
    pub fn visible(&self, model: ModelId, index: usize) -> Expr {
        match self.ability(model) {
            None => filter::never(),
            Some(a) => visible(a, index),
        }
    }

    fn visible_all(&self, model: ModelId, fields: &[usize]) -> Expr {
        filter::and(fields.iter().map(|f| self.visible(model, *f)).collect())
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
            filter::or(
                mask.groups
                    .iter()
                    .filter(|(_, cols)| cols.contains(&index))
                    .map(|(f, _)| f.clone())
                    .collect(),
            )
        }
    }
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

/// [`to_expr`] for client input, restricted by `guard`.
pub fn to_guarded_expr(meta: &Meta, model: ModelId, input: &Gql, guard: &Guard) -> Result<Expr, Error> {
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
            "AND" => operands.push(filter::and(list(value, |v| to_guarded_expr(meta, model, v, guard))?)),
            "OR" => operands.push(filter::or(list(value, |v| to_guarded_expr(meta, model, v, guard))?)),
            "NOT" => operands.push(filter::not(to_guarded_expr(meta, model, value, guard)?)),
            _ => {
                if let Some(column) = m.column(key) {
                    let path = Path::field(model, column.index);
                    operands.push(filter::and(vec![
                        guard.visible(model, column.index),
                        column_filter(&path, &column.ty, value)?,
                    ]));
                } else if let Some(r) = m.relation(key) {
                    let inner = filter::and(vec![
                        to_guarded_expr(meta, r.target, value, guard)?,
                        guard.read_filter(r.target),
                        guard.visible_all(r.target, &r.target_fields),
                    ]);
                    let path = Path::field(model, r.index);
                    let related = if r.many {
                        filter::any(path, r.target, inner)
                    } else {
                        let mut query = Query::new_select(r.target, inner);
                        query.single = false;
                        Expr::in_subquery(path.into_stmt(), query)
                    };
                    operands.push(filter::and(vec![guard.visible_all(model, &r.source_fields), related]));
                } else {
                    return Err(Error::new(format!(
                        "unknown field `{key}` in the where argument of `{}`",
                        m.name
                    )));
                }
            }
        }
    }
    Ok(filter::and(operands))
}

/// Turns a model's where input into a filter on that model. `prefix` is the
/// path from the queried model to `model` when filtering through belongs-to
/// relations.
pub fn to_expr(
    meta: &Meta,
    model: ModelId,
    input: &Gql,
    prefix: Option<&Path>,
) -> Result<Expr, Error> {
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
            "AND" => operands.push(filter::and(list(value, |v| {
                to_expr(meta, model, v, prefix)
            })?)),
            "OR" => operands.push(filter::or(list(value, |v| {
                to_expr(meta, model, v, prefix)
            })?)),
            "NOT" => operands.push(filter::not(to_expr(meta, model, value, prefix)?)),
            _ => {
                if let Some(column) = m.column(key) {
                    let path = extend(prefix, model, column.index);
                    operands.push(column_filter(&path, &column.ty, value)?);
                } else if let Some(relation) = m.relation(key) {
                    let path = extend(prefix, model, relation.index);
                    if relation.many {
                        let inner = to_expr(meta, relation.target, value, None)?;
                        operands.push(filter::any(path, relation.target, inner));
                    } else {
                        operands.push(to_expr(meta, relation.target, value, Some(&path))?);
                    }
                } else {
                    return Err(Error::new(format!(
                        "unknown field `{key}` in the where argument of `{}`",
                        m.name
                    )));
                }
            }
        }
    }
    Ok(filter::and(operands))
}

fn list(value: &Gql, f: impl Fn(&Gql) -> Result<Expr, Error>) -> Result<Vec<Expr>, Error> {
    match value {
        Gql::List(items) => items.iter().map(f).collect(),
        other => Ok(vec![f(other)?]),
    }
}

fn values(ty: &Type, value: &Gql) -> Result<Vec<toasty_core::stmt::Value>, Error> {
    match value {
        Gql::List(items) => items.iter().map(|v| from_gql(ty, v)).collect(),
        other => Ok(vec![from_gql(ty, other)?]),
    }
}

fn string(value: &Gql) -> Result<String, Error> {
    match value {
        Gql::String(s) => Ok(s.clone()),
        other => Err(Error::new(format!("expected a string pattern, got {other}"))),
    }
}

/// A column's operator object, e.g. `{ eq: 1 }` or `{ in: [1, 2], NOT: {...} }`.
/// A bare value is shorthand for `eq`.
pub fn column_filter(path: &Path, ty: &Type, value: &Gql) -> Result<Expr, Error> {
    let Gql::Object(ops) = value else {
        return Ok(filter::compare(path.clone(), Op::Eq, from_gql(ty, value)?));
    };
    let mut operands = Vec::new();
    for (op, arg) in ops {
        if matches!(arg, Gql::Null) {
            continue;
        }
        let p = || path.clone();
        operands.push(match op.as_str() {
            "eq" | "ne" | "gt" | "gte" | "lt" | "lte" => {
                filter::compare(p(), Op::parse(op.as_str())?, from_gql(ty, arg)?)
            }
            "in" => filter::in_list(p(), values(ty, arg)?),
            "notIn" => filter::not_in_list(p(), values(ty, arg)?),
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
            "AND" => filter::and(list(arg, |v| column_filter(path, ty, v))?),
            "OR" => filter::or(list(arg, |v| column_filter(path, ty, v))?),
            "NOT" => filter::not(column_filter(path, ty, arg)?),
            other => return Err(Error::new(format!("unknown filter operator `{other}`"))),
        });
    }
    Ok(filter::and(operands))
}
