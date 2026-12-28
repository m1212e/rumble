//! JavaScript values on their way through the engine, which only knows JSON: a
//! scalar's `parse` may return a bigint, a `Date` or anything else.
//!
//! Arguments are parsed right before their resolver is called, with nothing in
//! between. So such a value waits here, and a mark in the JSON takes its place.

use std::cell::RefCell;

use js_sys::{Array, Math, Object, Reflect};
use rumble_core::{Error, ErrorCode};
use serde_json::{Value as Json, json};
use wasm_bindgen::prelude::*;

use crate::convert::{js_to_json, to_js};
use crate::js;

thread_local! {
    static HELD: RefCell<Vec<JsValue>> = const { RefCell::new(vec![]) };

    /// The one key of a mark, which clients can't guess.
    static MARK: String = format!("rumble:{}{}", Math::random(), Math::random());
}

/// `value` as JSON: itself, or the mark of what is held for it.
pub(super) fn hold(value: JsValue) -> Result<Json, JsValue> {
    let is_json = value.is_string() || value.as_bool().is_some() || value.as_f64().is_some_and(f64::is_finite);
    if is_json || value.is_null() || value.is_undefined() {
        return js_to_json(&value);
    }

    HELD.with_borrow_mut(|held| {
        held.push(value);
        Ok(marked(json!(held.len() - 1)))
    })
}

/// `json` for JavaScript, with what is held for its marks.
pub(super) fn with_held(json: &Json) -> Result<JsValue, JsValue> {
    let value = to_js(json)?;
    HELD.with_borrow(|held| if held.is_empty() { Ok(value) } else { put_back(value, held) })
}

/// The arguments of a resolver, for which nothing is held any more.
pub(super) fn arguments(json: &Json) -> Result<JsValue, JsValue> {
    let arguments = with_held(json);
    HELD.take();
    arguments
}

fn put_back(value: JsValue, held: &[JsValue]) -> Result<JsValue, JsValue> {
    if !value.is_object() {
        return Ok(value);
    }

    let mark = MARK.with(|mark| js::get(&value, mark))?;
    if let Some(index) = mark.as_f64() {
        return Ok(held.get(index as usize).cloned().unwrap_or_default());
    }

    if let Some(items) = value.dyn_ref::<Array>() {
        for (at, item) in items.iter().enumerate() {
            items.set(at as u32, put_back(item, held)?);
        }

        return Ok(value);
    }

    for key in Object::keys(value.unchecked_ref::<Object>()) {
        Reflect::set(&value, &key, &put_back(Reflect::get(&value, &key)?, held)?)?;
    }

    Ok(value)
}

/// Stands for a result that has no value because of `error`.
pub(super) fn failed(error: &Error) -> Json {
    let code = error.code().map(|code| code.name().to_owned());
    marked(json!({ "message": error.message(), "internal": error.is_internal(), "code": code }))
}

/// `value`, or the error it stands for.
pub(super) fn delivered(value: Json) -> Result<Json, Error> {
    let Some(failure) = MARK.with(|mark| value.get(mark)) else { return Ok(value) };

    let message = failure["message"].as_str().unwrap_or_default();
    if failure["internal"] == true {
        return Err(Error::internal(message));
    }

    let error = Error::new(message);
    Err(match failure["code"].as_str().and_then(ErrorCode::from_name) {
        Some(code) => error.with_code(code),
        None => error,
    })
}

fn marked(content: Json) -> Json {
    MARK.with(|mark| json!({ mark: content }))
}
