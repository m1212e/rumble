//! What ability rules grant, read from the JS values users write: `"allow"`,
//! a filter, or `{ where, columns, limit }`. A value that is none of these is
//! refused, so a mistake never grants more than intended.

use super::config::{get, json_text};
use super::*;
use crate::setup::Schema;

/// The answer of a dynamic rule. `null` and `undefined` grant nothing.
pub(crate) fn outcome(schema: Schema<'_>, table: &str, answer: &JsValue, fields: &JsValue) -> Result<Outcome, JsValue> {
    if answer.is_null() || answer.is_undefined() {
        return Ok(Outcome::Deny);
    }

    if answer.as_string().as_deref() == Some("allow") {
        return Ok(Outcome::Allow);
    }

    grant(schema, table, answer, fields).map(Outcome::Grant)
}

/// A filter, or `{ where, columns, limit }`; a `where` function is called
/// with the `fields` of the table.
pub(crate) fn grant(schema: Schema<'_>, table: &str, value: &JsValue, fields: &JsValue) -> Result<Grant, JsValue> {
    if let Some(filter) = Filter::read(value)? {
        return Ok(Grant { filter: Some(filter.expr), ..Default::default() });
    }

    if !value.is_object() || Array::is_array(value) {
        return Err(err(format!(
            "rumble: an ability of \"{table}\" needs a filter or `{{ where, columns, limit }}`, got {}",
            json_text(value)
        )));
    }

    let mut condition = get(value, "where")?;
    if let Some(f) = condition.dyn_ref::<Function>() {
        condition = f.call1(value, fields)?;
    }

    Ok(Grant {
        filter: where_object::read(schema, table, &condition)?.map(|f| f.expr),
        columns: columns(schema, table, &get(value, "columns")?)?,
        limit: limit(table, &get(value, "limit")?)?,
    })
}

/// The granted columns of `["id", "email"]` or `{ id: true, email: false }`;
/// `None` for all. A map that only hides columns grants the others.
fn columns(schema: Schema<'_>, table: &str, value: &JsValue) -> Result<Option<Vec<String>>, JsValue> {
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }

    let refused = || {
        err(format!(
            "rumble: `columns` in an ability of \"{table}\" needs a list of names or a map of booleans, got {}",
            json_text(value)
        ))
    };

    if let Some(names) = value.dyn_ref::<Array>() {
        return names.iter().map(|name| name.as_string().ok_or_else(refused)).collect::<Result<_, _>>().map(Some);
    }

    if !value.is_object() {
        return Err(refused());
    }

    let (mut shown, mut hidden) = (Vec::new(), Vec::new());
    for (name, flag) in config::entries(value) {
        if flag.is_undefined() {
            continue;
        }

        if flag.as_bool().ok_or_else(refused)? { shown.push(name) } else { hidden.push(name) }
    }

    if !shown.is_empty() || hidden.is_empty() {
        return Ok(Some(shown));
    }

    let all = &schema.meta.by_name(table).map_err(err)?.columns;
    Ok(Some(all.iter().map(|c| c.name.clone()).filter(|name| !hidden.contains(name)).collect()))
}

fn limit(table: &str, value: &JsValue) -> Result<Option<i64>, JsValue> {
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }

    value.as_f64().map(|limit| Some(limit as i64)).ok_or_else(|| {
        err(format!("rumble: `limit` in an ability of \"{table}\" needs a number, got {}", json_text(value)))
    })
}
