//! Drizzle's relational filter objects (`{ title: { ilike: "%a%" }, author:
//! { active: true } }`) as filters, with Drizzle's semantics: a relation's
//! filter means "some related row matches" and `EmptyFilter` is skipped.
//! `None` stands for no condition.

use super::config::json_text;
use super::*;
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
        return Err(refused(format!("expected a filter for \"{table}\", got {}", json_text(value))));
    }

    filter(schema, table, value)
}

fn filter(schema: Schema<'_>, table: &str, value: &JsValue) -> Result<Option<Filter>, JsValue> {
    all(entries(value)?, |key, value| {
        if let Some(logic) = logic(key, value, |sub| filter(schema, table, sub)) {
            return logic;
        }

        if key == "RAW" {
            return Err(refused(format!(
                "`RAW` filters are not supported on \"{table}\": use rumble's filter builder or a Drizzle query"
            )));
        }

        let Some(path) = FieldPath::resolve(schema, table, &[key])? else {
            return Err(refused(format!("unknown filter field \"{key}\" on \"{table}\"")));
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
    Ok(filter(schema, path.table(), value)?.map(|inner| path.some(&inner)))
}

/// A column's filter object (`{ gt: 1, lt: 9 }`) or value (`1`).
fn column(path: &FieldPath, name: &str, value: &JsValue) -> Result<Option<Filter>, JsValue> {
    if value.is_null() {
        return Err(refused(format!("`null` is no value to filter \"{name}\" by: use `{{ isNull: true }}`")));
    }

    if !is_empty_filter(value) && (!value.is_object() || value.is_instance_of::<js_sys::Date>()) {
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
            .map_err(|arg| refused(format!("`{op}` on \"{name}\" needs a list, got {}", json_text(&arg))))
    };

    let pattern = || {
        arg.as_string()
            .ok_or_else(|| refused(format!("`{op}` on \"{name}\" needs a string pattern, got {}", json_text(arg))))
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
            return Err(refused(format!("`{op}` is not supported in filters yet (\"{name}\")")));
        }
        _ => return Err(refused(format!("unknown filter operator \"{op}\" on \"{name}\""))),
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
        return Some(Err(refused(format!(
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
        return Err(refused("unexpected `undefined` in a filter: use `EmptyFilter` to skip a field"));
    }

    if !value.is_object() || Array::is_array(value) {
        return Err(refused(format!("expected a filter object, got {}", json_text(value))));
    }

    let mut out = Vec::new();
    for (key, value) in config::entries(value) {
        if value.is_undefined() {
            return Err(refused(format!(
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
    value.is_symbol() && *value == JsValue::from(js_sys::Symbol::for_("drizzle:EmptyFilter"))
}

fn refused(message: impl std::fmt::Display) -> JsValue {
    rumble_err(rumble::Error::bad_request(format!("rumble: {message}")))
}
