//! Drizzle's relational filter objects (`{ title: { ilike: "%a%" }, author:
//! { active: true } }`) as filters, with Drizzle's semantics: a relation's
//! filter means "some related row matches" and `EmptyFilter` is skipped.
//! `None` stands for no condition.

use js_sys::{Array, Date, Promise, Symbol, Uint8Array};
use rumble_core::filter;
use toasty_core::stmt::Expr;
use wasm_bindgen::prelude::*;

use crate::errors::rumble_err;
use crate::filters::{FieldPath, Filter};
use crate::js::{self, json_text};
use crate::setup::Schema;

/// What users write as `where`: a filter or one of Drizzle's filter objects.
pub fn read(schema: Schema<'_>, table: &str, value: &JsValue) -> Result<Option<Filter>, JsValue> {
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }

    if let Some(filter) = Filter::read(value)? {
        return Ok(Some(filter));
    }

    if !value.is_object() && !is_empty_filter(value) {
        return Err(filter_error(format!("expected a filter for \"{table}\", got {}", json_text(value))));
    }

    conditions(schema, table, value)
}

fn conditions(schema: Schema<'_>, table: &str, value: &JsValue) -> Result<Option<Filter>, JsValue> {
    all(entries(value)?, |key, value| {
        if let Some(logic) = logic(key, value, |sub| conditions(schema, table, sub)) {
            return logic;
        }

        if key == "RAW" {
            return Err(filter_error(format!(
                "`RAW` filters are not supported on \"{table}\": use rumble's filter builder or a Drizzle query"
            )));
        }

        let Some(path) = FieldPath::resolve(schema, table, &[key])? else {
            return Err(filter_error(format!("unknown filter field \"{key}\" on \"{table}\"")));
        };

        if path.is_column() { column(&path, &format!("{table}.{key}"), value) } else { relation(schema, &path, value) }
    })
}

/// A relation's filter: `true`/`false` for exists, or a filter object.
fn relation(schema: Schema<'_>, path: &FieldPath, value: &JsValue) -> Result<Option<Filter>, JsValue> {
    if let Some(wanted) = value.as_bool() {
        let exists = path.some(&Filter::always());
        return Ok(Some(if wanted { exists } else { exists.not() }));
    }

    // Drizzle skips a relation filter that filters nothing
    Ok(conditions(schema, path.table(), value)?.map(|inner| path.some(&inner)))
}

/// A column's filter object (`{ gt: 1, lt: 9 }`) or value (`1`).
fn column(path: &FieldPath, name: &str, value: &JsValue) -> Result<Option<Filter>, JsValue> {
    if value.is_null() {
        return Err(filter_error(format!("`null` is no value to filter \"{name}\" by: use `{{ isNull: true }}`")));
    }

    let is_value = !value.is_object() || value.is_instance_of::<Date>() || value.is_instance_of::<Uint8Array>();
    if is_value && !is_empty_filter(value) {
        return path.eq(value.clone()).map(Some);
    }

    all(entries(value)?, |op, arg| {
        logic(op, arg, |sub| column(path, name, sub)).unwrap_or_else(|| operator(path, name, op, arg))
    })
}

/// One operator of a column's filter object, e.g. `gt: 1`.
fn operator(path: &FieldPath, name: &str, op: &str, arg: &JsValue) -> Result<Option<Filter>, JsValue> {
    let value = || arg.clone();
    let list = || {
        value()
            .dyn_into::<Array>()
            .map_err(|arg| filter_error(format!("`{op}` on \"{name}\" needs a list, got {}", json_text(&arg))))
    };

    let pattern = || {
        arg.as_string()
            .ok_or_else(|| filter_error(format!("`{op}` on \"{name}\" needs a string pattern, got {}", json_text(arg))))
    };

    let filter = match op {
        "eq" => path.eq(value())?,
        "ne" => path.ne(value())?,
        "gt" => path.gt(value())?,
        "gte" => path.gte(value())?,
        "lt" => path.lt(value())?,
        "lte" => path.lte(value())?,
        "in" => path.in_list(list()?)?,
        "notIn" => path.not_in(list()?)?,
        "like" => path.like(pattern()?),
        "ilike" => path.ilike(pattern()?),
        "notLike" => path.like(pattern()?).not(),
        "notIlike" => path.ilike(pattern()?).not(),
        // `false` is no condition
        "isNull" | "isNotNull" if arg.is_falsy() => return Ok(None),
        "isNull" => path.is_null(),
        "isNotNull" => path.is_not_null(),
        "arrayContains" | "arrayContained" | "arrayOverlaps" => {
            return Err(filter_error(format!("`{op}` is not supported in filters yet (\"{name}\")")));
        }
        _ => return Err(filter_error(format!("unknown filter operator \"{op}\" on \"{name}\""))),
    };

    Ok(Some(filter))
}

/// `OR`, `AND` or `NOT` of filter objects; `None` for other keys.
fn logic(
    key: &str,
    value: &JsValue,
    recurse: impl Fn(&JsValue) -> Result<Option<Filter>, JsValue>,
) -> Option<Result<Option<Filter>, JsValue>> {
    let combine = match key {
        "AND" => filter::and,
        "OR" => filter::or,
        "NOT" => return Some(recurse(value).map(|f| f.map(|f| f.not()))),
        _ => return None,
    };

    let Some(items) = value.dyn_ref::<Array>().filter(|items| items.length() > 0) else {
        return Some(Err(filter_error(format!(
            "`{key}` in a filter needs a non-empty list (leave it out or use `EmptyFilter` to skip it)"
        ))));
    };

    let parts: Result<Vec<_>, _> = items.iter().map(|item| recurse(&item)).collect();
    Some(parts.map(|parts| join(parts, combine)))
}

/// Every condition of a filter object's entries.
fn all(
    entries: Vec<(String, JsValue)>,
    each: impl Fn(&str, &JsValue) -> Result<Option<Filter>, JsValue>,
) -> Result<Option<Filter>, JsValue> {
    let parts: Result<Vec<_>, _> = entries.iter().map(|(key, value)| each(key, value)).collect();
    Ok(join(parts?, filter::and))
}

fn join(parts: Vec<Option<Filter>>, combine: fn(Vec<Expr>) -> Expr) -> Option<Filter> {
    let parts: Vec<_> = parts.into_iter().flatten().map(|f| f.expr).collect();
    (!parts.is_empty()).then(|| Filter { expr: combine(parts) })
}

/// The entries of a filter object, without those that are `EmptyFilter`.
fn entries(value: &JsValue) -> Result<Vec<(String, JsValue)>, JsValue> {
    if is_empty_filter(value) {
        return Ok(vec![]);
    }

    if value.is_undefined() {
        return Err(filter_error("unexpected `undefined` in a filter: use `EmptyFilter` to skip a field"));
    }

    if value.is_instance_of::<Promise>() {
        return Err(filter_error("expected a filter object, got a promise: `await` it before"));
    }

    if !value.is_object() || Array::is_array(value) || !js::is_plain(value) {
        return Err(filter_error(format!("expected a filter object, got {}", json_text(value))));
    }

    let mut out = Vec::new();
    for (key, value) in js::entries(value) {
        if value.is_undefined() {
            return Err(filter_error(format!(
                "unexpected `undefined` for \"{key}\" in a filter: use `EmptyFilter` to skip it"
            )));
        }

        if !is_empty_filter(&value) {
            out.push((key, value));
        }
    }

    Ok(out)
}

/// Drizzle's `EmptyFilter`, a registered symbol.
fn is_empty_filter(value: &JsValue) -> bool {
    value.is_symbol() && *value == JsValue::from(Symbol::for_("drizzle:EmptyFilter"))
}

/// A filter nobody can run. Like a bad request, as filters are often made of
/// what the client sent.
fn filter_error(message: impl std::fmt::Display) -> JsValue {
    rumble_err(rumble_core::Error::bad_request(format!("rumble: {message}")))
}
