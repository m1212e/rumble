//! The `where` argument of generated fields, turned into Toasty filters.

use async_graphql::Value as Gql;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Path, Type};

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
