//! JSON on its way between JavaScript and the engine.

use js_sys::{Array, JSON, JsString};
use serde::Serialize;
use serde_json::Value;
use wasm_bindgen::prelude::*;

use crate::errors::err;
use crate::{host, js};

pub(crate) fn js_to_json(v: &JsValue) -> Result<Value, JsValue> {
    if v.is_undefined() {
        return Ok(Value::Null);
    }

    // the values of most filters: no detour over JSON text
    if let Some(text) = v.as_string() {
        return Ok(Value::String(text));
    }

    if let Some(flag) = v.as_bool() {
        return Ok(Value::Bool(flag));
    }

    if v.is_bigint() {
        let digits = host::js_text(v)?;
        return Ok(digits.parse::<i64>().map_or(Value::String(digits), Into::into));
    }

    if let Ok(text) = JSON::stringify(v) {
        return serde_json::from_str(&text.as_string().unwrap_or_else(|| "null".into())).map_err(err);
    }

    // bigints inside; whatever else JSON can't hold throws again
    stringify_bigints(v)?;
    match v.dyn_ref::<Array>() {
        Some(items) => items.iter().map(|item| js_to_json(&item)).collect(),
        None => {
            let fields = js::entries(v).into_iter().filter(|(_, v)| !v.is_undefined() && !v.is_function());
            fields.map(|(name, value)| Ok((name, js_to_json(&value)?))).collect()
        }
    }
}

/// `JSON.stringify`, which also takes bigints; `null` for what JSON leaves out.
pub(crate) fn js_to_text(v: &JsValue) -> Result<String, JsValue> {
    let text = JSON::stringify(v).or_else(|_| stringify_bigints(v))?;
    Ok(text.as_string().unwrap_or_else(|| "null".into()))
}

/// `JSON.stringify` with bigints, which JSON doesn't have, as text.
pub(crate) fn stringify_bigints(v: &JsValue) -> Result<JsString, JsValue> {
    let replacer = Closure::<dyn Fn(JsValue, JsValue) -> Result<JsValue, JsValue>>::new(|_, value: JsValue| {
        if value.is_bigint() { host::js_text(&value).map(Into::into) } else { Ok(value) }
    });

    JSON::stringify_with_replacer(v, replacer.as_ref())
}

/// Hands JS a value. It crosses as one JSON text, which is much faster than
/// field by field.
pub(crate) fn to_js(value: &impl Serialize) -> Result<JsValue, JsValue> {
    JSON::parse(&serde_json::to_string(value).map_err(err)?)
}
