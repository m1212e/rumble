//! `parse`, `serialize` and `validate` of the app's own types.

use std::sync::Arc;

use js_sys::{Function, Number};
use rumble::engine::types::Codec;
use rumble::engine::{Error, scalars};
use serde_json::Value;
use wasm_bindgen::prelude::*;

use super::held;
use crate::convert::{js_to_json, to_js};
use crate::errors::js_error;
use crate::js::Js;

/// A synchronous JS function `(value) => value` as a codec; throwing rejects.
pub(super) fn codec(f: Function) -> Codec {
    let f = Js::new(f);

    Arc::new(move |value: Value| {
        let arg = to_js(&value).map_err(js_error)?;
        let out = f.call1(&JsValue::NULL, &arg).map_err(js_error)?;
        js_to_json(&out).map_err(js_error)
    })
}

/// A codec whose results resolvers get as they are, JSON or not. `f` may get
/// some of another one.
pub(super) fn holding(f: Function) -> Codec {
    let f = Js::new(f);

    Arc::new(move |value: Value| {
        let arg = held::with_held(&value).map_err(js_error)?;
        f.call1(&JsValue::NULL, &arg).and_then(held::hold).map_err(js_error)
    })
}

/// A `BigInt` argument, which JS resolvers get as a number: refused where that
/// number would be rounded.
pub(super) fn parse_js_big_int(value: Value) -> Result<Value, Error> {
    let number = scalars::parse_big_int(&value)?;
    if number.unsigned_abs() > Number::MAX_SAFE_INTEGER as u64 {
        return Err(Error::new(format!("Too large for this argument: {number}")));
    }

    Ok(number.into())
}
