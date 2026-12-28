//! Values on their way to and from the database client.

use js_sys::{Array, Date, Uint8Array};
use toasty_core::stmt::{Type, Value};
use wasm_bindgen::prelude::*;

use super::js_err;
use super::pg_text::{Oid, bad, read};
use crate::convert::js_to_text;

pub(crate) fn param(value: &Value) -> toasty_core::Result<JsValue> {
    Ok(match value {
        Value::Null => JsValue::NULL,
        Value::Bool(b) => JsValue::from_bool(*b),
        Value::I8(n) => JsValue::from(*n),
        Value::I16(n) => JsValue::from(*n),
        Value::I32(n) => JsValue::from(*n),
        Value::U8(n) => JsValue::from(*n),
        Value::U16(n) => JsValue::from(*n),
        Value::U32(n) => JsValue::from(*n),
        // as a string so 64-bit ids keep their precision; Postgres casts it
        Value::I64(n) => JsValue::from_str(&n.to_string()),
        Value::U64(n) => JsValue::from_str(&n.to_string()),
        Value::F32(n) => JsValue::from(*n),
        Value::F64(n) => JsValue::from(*n),
        Value::String(s) => JsValue::from_str(s),
        Value::Bytes(bytes) => Uint8Array::from(&bytes[..]).into(),
        Value::List(items) => items.iter().map(param).collect::<toasty_core::Result<Array>>()?.into(),
        other => {
            return Err(toasty_core::Error::unsupported_feature(format!("the parameter {other:?} in the JS driver")));
        }
    })
}

/// A value as the client handed it over. node-postgres hands over the text
/// Postgres sent, whose type `oid` names; a host's driver may also give
/// numbers, dates, lists and the like.
pub(crate) fn cell(value: JsValue, ty: Option<&Type>, oid: Oid) -> toasty_core::Result<Value> {
    if value.is_null() || value.is_undefined() {
        return Ok(Value::Null);
    }

    if let Some(text) = value.as_string() {
        return read(text, ty, oid);
    }

    if let (Some(bytes), Some(Type::Bytes)) = (value.dyn_ref::<Uint8Array>(), ty) {
        return Ok(Value::Bytes(bytes.to_vec()));
    }

    if let Some(Type::List(item)) = ty {
        let items: Array = value.dyn_into().map_err(|_| bad("array"))?;
        return Ok(Value::List(items.iter().map(|v| cell(v, Some(item), oid)).collect::<Result<_, _>>()?));
    }

    if let Some(b) = value.as_bool() {
        return match ty {
            Some(Type::Bool) | None => Ok(Value::Bool(b)),
            _ => read(b.to_string(), ty, oid),
        };
    }

    match (value.as_f64(), ty) {
        (Some(n), Some(Type::F32)) => Ok(Value::F32(n as f32)),
        (Some(n), Some(Type::F64) | None) => Ok(Value::F64(n)),
        (Some(n), _) => read(n.to_string(), ty, oid),
        (None, None) => Ok(Value::Null),
        (None, Some(_)) => read(object_text(&value)?, ty, oid),
    }
}

/// A bigint, a date or parsed JSON as the text the engine reads.
fn object_text(value: &JsValue) -> toasty_core::Result<String> {
    if let Some(n) = value.dyn_ref::<js_sys::BigInt>() {
        return Ok(n.to_string(10).map_err(|_| bad("integer"))?.into());
    }

    if let Some(date) = value.dyn_ref::<Date>() {
        // `toISOString` throws for an invalid one
        return if date.get_time().is_nan() { Err(bad("timestamp")) } else { Ok(date.to_iso_string().into()) };
    }

    js_to_text(value).map_err(js_err)
}
