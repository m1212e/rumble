//! What ability rules grant, read from the JS values users write: `"allow"`,
//! a filter, or `{ where, columns, limit }`. A value that is none of these is
//! refused, so a mistake never grants more than intended.

use js_sys::{Array, Function};
use rumble::engine::{Grant, ListLimit, Outcome};
use wasm_bindgen::prelude::*;

use crate::errors::{err, error_text};
use crate::filters::Filter;
use crate::js::{self, get, json_text};
use crate::setup::Schema;
use crate::where_object;

/// The answer of a dynamic rule. `null` and `undefined` grant nothing.
pub(crate) fn outcome(schema: Schema<'_>, table: &str, answer: &JsValue, fields: &JsValue) -> Result<Outcome, JsValue> {
    if answer.is_null_or_undefined() {
        return Ok(Outcome::Deny);
    }

    if answer.as_string().as_deref() == Some("allow") {
        return Ok(Outcome::Allow);
    }

    grant(schema, table, answer, fields).map(Outcome::Grant)
}

/// What an ability may say.
const KEYS: [&str; 3] = ["where", "columns", "limit"];

/// How to say what an empty rule may have meant.
const EVERY_ROW: &str = "to grant every row, answer \"allow\" or leave out `when`";

/// A filter, or `{ where, columns, limit }`; a `where` function is called
/// with the `fields` of the table.
pub(crate) fn grant(schema: Schema<'_>, table: &str, value: &JsValue, fields: &JsValue) -> Result<Grant, JsValue> {
    if Filter::read(value)?.is_some() {
        return Ok(Grant { filter: Some(rule_filter(schema, table, value)?.expr), ..Default::default() });
    }

    if !value.is_object() || Array::is_array(value) || !js::is_plain(value) {
        return Err(rule_error(format!(
            "an ability of \"{table}\" needs a filter or `{{ where, columns, limit }}`, got {}",
            json_text(value)
        )));
    }

    if let Some((key, _)) = js::entries(value).iter().find(|(key, _)| !KEYS.contains(&key.as_str())) {
        return Err(rule_error(format!(
            "unknown `{key}` in an ability of \"{table}\": it knows `where`, `columns` and `limit`, \
             and conditions belong into `where`"
        )));
    }

    // `userId ? { where } : {}` would open the table to callers without an id
    let parts = js::entries(value);
    if parts.is_empty() {
        return Err(rule_error(format!("an ability of \"{table}\" is empty: {EVERY_ROW}")));
    }

    if let Some((key, _)) = parts.iter().find(|(_, part)| part.is_undefined()) {
        return Err(rule_error(format!(
            "`{key}` in an ability of \"{table}\" is undefined: it may have been meant as a restriction, so leave it out"
        )));
    }

    Ok(Grant {
        filter: condition(schema, table, value, fields)?.map(|f| f.expr),
        columns: columns(schema, table, &get(value, "columns")?)?,
        limit: limit(table, &get(value, "limit")?)?,
    })
}

/// The `where` of an ability. One that is there without a condition lost it
/// on the way.
fn condition(schema: Schema<'_>, table: &str, value: &JsValue, fields: &JsValue) -> Result<Option<Filter>, JsValue> {
    if !js::has(value, "where")? {
        return Ok(None);
    }

    let mut condition = get(value, "where")?;
    if let Some(f) = condition.dyn_ref::<Function>() {
        condition = f.call1(value, fields).map_err(|e| hidden_mistake("", e))?;
    }

    if condition.is_null_or_undefined() {
        return Err(rule_error(format!(
            "`where` in an ability of \"{table}\" is {}: {EVERY_ROW}",
            json_text(&condition)
        )));
    }

    rule_filter(schema, table, &condition).map(Some)
}

fn rule_filter(schema: Schema<'_>, table: &str, condition: &JsValue) -> Result<Filter, JsValue> {
    let of = format!("the condition of an ability of \"{table}\": ");
    where_object::read_strictly(schema, table, condition).map_err(|e| hidden_mistake(&of, e))
}

/// The granted columns of `["id", "email"]` or `{ id: true, email: false }`;
/// `None` for all. A map that only hides columns grants the others.
fn columns(schema: Schema<'_>, table: &str, value: &JsValue) -> Result<Option<Vec<String>>, JsValue> {
    let all = &schema.meta.by_name(table).map_err(err)?.columns;
    let known = |name: String| match all.iter().any(|column| column.name == name) {
        true => Ok(name),
        false => Err(rule_error(format!("unknown column \"{name}\" in `columns` of an ability of \"{table}\""))),
    };

    if value.is_undefined() {
        return Ok(None);
    }

    let wrong = || {
        rule_error(format!(
            "`columns` in an ability of \"{table}\" needs a list of names or a map of booleans, got {}",
            json_text(value)
        ))
    };

    if let Some(names) = value.dyn_ref::<Array>() {
        return names.iter().map(|name| known(name.as_string().ok_or_else(wrong)?)).collect::<Result<_, _>>().map(Some);
    }

    if !value.is_object() {
        return Err(wrong());
    }

    let (mut shown, mut hidden) = (Vec::new(), Vec::new());
    let mut unclear = false;
    for (name, flag) in js::entries(value) {
        let name = known(name)?;
        if flag.is_undefined() {
            unclear = true;
            continue;
        }

        if flag.as_bool().ok_or_else(wrong)? { shown.push(name) } else { hidden.push(name) }
    }

    if !shown.is_empty() || hidden.is_empty() {
        return Ok(Some(shown));
    }

    // that column would show with the others
    if unclear {
        return Err(wrong());
    }

    Ok(Some(all.iter().map(|c| c.name.clone()).filter(|name| !hidden.contains(name)).collect()))
}

/// The rows a read may return: `null` for all of them, `undefined` for as many
/// as the default limit says.
fn limit(table: &str, value: &JsValue) -> Result<ListLimit, JsValue> {
    if value.is_undefined() {
        return Ok(ListLimit::Default);
    }

    if value.is_null() {
        return Ok(ListLimit::Unlimited);
    }

    let limit = value.as_f64().filter(|limit| *limit >= 0.0 && limit.fract() == 0.0);
    limit.map(|limit| ListLimit::Rows(limit as i64)).ok_or_else(|| {
        rule_error(format!("`limit` in an ability of \"{table}\" needs a whole number, got {}", json_text(value)))
    })
}

/// What the code of a rule threw. A `RumbleError` of the app is for the client,
/// but not what rumble says about the filters in it.
pub(crate) fn hidden_mistake(of: &str, thrown: JsValue) -> JsValue {
    match error_text(&thrown).strip_prefix("rumble: ") {
        Some(mistake) => rule_error(format!("{of}{mistake}")),
        None => thrown,
    }
}

/// A mistake in a rule. No `RumbleError`: a client whose request ran into it
/// must not learn about the rules.
fn rule_error(message: String) -> JsValue {
    err(format!("rumble: {message}"))
}
