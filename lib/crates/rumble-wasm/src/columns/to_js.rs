//! Values of the engine as JavaScript has them.

use std::io::Write;

use js_sys::{Array, BigInt, Date, Function, Reflect, Uint8Array};
use rumble::engine::meta::ColumnMeta;
use toasty_core::stmt::{Type, Value};
use wasm_bindgen::prelude::*;

use super::Column;
use crate::convert::js_to_json;
use crate::driver::pg_text::postgres_time;
use crate::errors::err;
use crate::js::Js;

/// How a value is written into the JSON that carries rows to JavaScript.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Form {
    /// Numbers, booleans and text as they are.
    Plain,

    /// Text that is JSON already.
    Document,

    /// A number as text, so it keeps every digit.
    Digits,

    /// The text of a number as a number.
    Number,

    /// A timestamp as Postgres writes it.
    PostgresTime { zone: bool },
}

/// What JSON has no form for, made from the parsed value.
pub(super) enum Convert {
    None,
    Date,
    BigInt,
    Bytes,
    Call(Js<Function>),
}

impl Column {
    /// The value node-postgres gives Drizzle, which its functions start from.
    pub(super) fn raw(meta: &ColumnMeta, ty: &str) -> (Form, Convert) {
        match ty {
            "json" | "jsonb" | "point" | "circle" => (Form::Document, Convert::None),
            "bytea" => (Form::Plain, Convert::Bytes),
            _ if ty.starts_with("timestamp") => {
                (Form::PostgresTime { zone: ty == "timestamptz" || ty.ends_with("with time zone") }, Convert::None)
            }
            _ if *meta.item_type() == Type::I64 => (Form::Digits, Convert::None),
            _ => (Form::Plain, Convert::None),
        }
    }

    /// Writes `value`; whether it has to be [`converted`](Self::converted).
    pub(super) fn write_json(&self, out: &mut Vec<u8>, value: &Value) -> bool {
        match (value, self.form) {
            (Value::Null, _) => {
                out.extend_from_slice(b"null");
                return false;
            }
            (Value::List(items), _) => {
                let mut convert = false;
                out.push(b'[');

                for (at, item) in items.iter().enumerate() {
                    if at > 0 {
                        out.push(b',');
                    }

                    convert |= self.write_json(out, item);
                }

                out.push(b']');
                return convert || self.from_driver.is_some();
            }
            (Value::String(s), Form::Document) if is_json(s) => out.extend_from_slice(s.as_bytes()),
            (Value::String(s), Form::Number) => return self.write_number(out, s.parse().unwrap_or(f64::NAN), s),
            (Value::String(s), Form::PostgresTime { zone }) => string(out, &postgres_time(s, zone)),
            (Value::String(s), _) => string(out, s),
            (Value::Bool(b), _) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
            (Value::I64(n), Form::Digits) => {
                let _ = write!(out, "\"{n}\"");
            }
            (Value::I64(n), _) => {
                let _ = write!(out, "{n}");
            }
            (Value::I32(n), _) => {
                let _ = write!(out, "{n}");
            }
            (Value::I16(n), _) => {
                let _ = write!(out, "{n}");
            }
            (Value::F32(n), _) => return self.write_number(out, (*n).into(), rumble::engine::value::real(*n)),
            (Value::F64(n), _) => return self.write_number(out, *n, n),
            (other, _) => {
                let _ = write!(out, "{}", rumble::engine::value::to_json(other));
            }
        }

        !matches!(self.convert, Convert::None) || self.from_driver.is_some()
    }

    /// `text` is how `number` reads. JSON has no `NaN`, and `Infinity` only as
    /// a number too large.
    fn write_number(&self, out: &mut Vec<u8>, number: f64, text: impl std::fmt::Display) -> bool {
        let _ = match number {
            f64::INFINITY => write!(out, "1e999"),
            f64::NEG_INFINITY => write!(out, "-1e999"),
            n if n.is_nan() => write!(out, "\"NaN\""),
            _ => write!(out, "{text}"),
        };

        number.is_nan() || self.from_driver.is_some()
    }

    /// The value of a resolver, from what [`write_json`](Self::write_json) wrote.
    pub(super) fn converted(&self, value: JsValue) -> Result<JsValue, JsValue> {
        let value = match value.dyn_ref::<Array>().filter(|_| self.meta.list) {
            Some(items) => {
                let items = items.iter().map(|item| if item.is_null() { Ok(item) } else { self.convert(item) });
                items.collect::<Result<Array, _>>()?.into()
            }
            None => self.convert(value)?,
        };

        match &self.from_driver {
            Some(from_driver) => from_driver.call1(&JsValue::UNDEFINED, &value),
            None => Ok(value),
        }
    }

    fn convert(&self, value: JsValue) -> Result<JsValue, JsValue> {
        Ok(match &self.convert {
            Convert::Date => Date::new(&value).into(),
            Convert::BigInt => BigInt::new(&value)?.into(),
            Convert::Bytes => bytes(&value)?,
            Convert::Call(function) => function.call1(&JsValue::UNDEFINED, &value)?,
            // `NaN` of a column of numbers
            Convert::None if self.form == Form::Number || self.is_float() => {
                if value.is_string() {
                    JsValue::from_f64(f64::NAN)
                } else {
                    value
                }
            }
            Convert::None => value,
        })
    }

    fn is_float(&self) -> bool {
        matches!(self.meta.item_type(), Type::F32 | Type::F64)
    }
}

/// The bytes of a column, from their base64 text.
fn bytes(text: &JsValue) -> Result<JsValue, JsValue> {
    match rumble::engine::value::from_json(&Type::Bytes, &js_to_json(text)?).map_err(err)? {
        Value::Bytes(bytes) => buffer(Uint8Array::from(&bytes[..])),
        _ => Ok(JsValue::NULL),
    }
}

/// `bytes` as a `Buffer`, as node-postgres gives, where the runtime has them.
fn buffer(bytes: Uint8Array) -> Result<JsValue, JsValue> {
    let buffer = Reflect::get(&js_sys::global(), &"Buffer".into())?;
    if !buffer.is_function() {
        return Ok(bytes.into());
    }

    let from: Function = Reflect::get(&buffer, &"from".into())?.dyn_into()?;
    from.call1(&buffer, &bytes)
}

fn is_json(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

fn string(out: &mut Vec<u8>, text: &str) {
    let _ = serde_json::to_writer(out, text);
}
