//! Values of JavaScript as the engine has them.

use js_sys::{Array, Date, Uint8Array};
use rumble::engine::meta::ScalarKind;
use rumble::engine::value::hex;
use toasty_core::stmt::{Type, Value};
use wasm_bindgen::prelude::*;

use super::Column;
use crate::convert::{js_to_json, js_to_text};
use crate::driver::pg_text::from_hex;
use crate::errors::err;
use crate::host;

/// How the driver value of a write becomes the text of a JSON column.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Encoding {
    /// The column holds no JSON.
    Value,

    Json,

    /// A custom type may have written the JSON text itself.
    JsonOrText,
}

impl Column {
    /// A value a resolver writes or filters by, as Drizzle would send it.
    pub(crate) fn value(&self, value: &JsValue) -> Result<Value, JsValue> {
        if value.is_null_or_undefined() {
            return Ok(Value::Null);
        }

        match &self.to_driver {
            Some(to_driver) => self.driver_value(&self.meta.ty, &to_driver.call1(&JsValue::UNDEFINED, value)?),
            None => self.driver_value(&self.meta.ty, value),
        }
    }

    fn driver_value(&self, ty: &Type, value: &JsValue) -> Result<Value, JsValue> {
        if value.is_null_or_undefined() {
            return Ok(Value::Null);
        }

        if let (Type::List(item), Some(items)) = (ty, value.dyn_ref::<Array>()) {
            return Ok(Value::List(items.iter().map(|v| self.driver_value(item, &v)).collect::<Result<_, _>>()?));
        }

        if self.encoding != Encoding::Value {
            return match value.as_string() {
                Some(text) if self.encoding == Encoding::JsonOrText => Ok(Value::String(text)),
                _ => Ok(Value::String(js_to_text(value)?)),
            };
        }

        // only JSON columns hold JSON, though others are read as such
        let kind = if self.meta.kind == ScalarKind::Json { ScalarKind::String } else { self.meta.kind };

        // before all others, as most values are texts: a rule may list hundreds
        if let Some(text) = value.as_string() {
            return match ty {
                // what a custom type writes: Postgres' own text
                Type::Bytes => from_hex(&text).map(Value::Bytes).ok_or_else(|| self.refused(value)),
                _ => rumble::engine::value::from_json_as(ty, kind, &text.into()).map_err(err),
            };
        }

        if let Some(bytes) = value.dyn_ref::<Uint8Array>() {
            let bytes = bytes.to_vec();
            return Ok(if *ty == Type::Bytes { Value::Bytes(bytes) } else { Value::String(hex(&bytes)) });
        }

        if let Some(n) = value.as_f64() {
            match ty {
                Type::F64 => return Ok(Value::F64(n)),
                Type::F32 if n.is_finite() && (n as f32).is_infinite() => return Err(self.refused(value)),
                Type::F32 => return Ok(Value::F32(n as f32)),
                // `numeric` holds them, too
                Type::String if !n.is_finite() => return Ok(Value::String(host::js_text(value)?)),
                // JSON would make them null
                _ if !n.is_finite() => return Err(self.refused(value)),
                _ => {}
            }
        }

        // as would an invalid date
        if value.dyn_ref::<Date>().is_some_and(|date| date.get_time().is_nan()) {
            return Err(self.refused(value));
        }

        rumble::engine::value::from_json_as(ty, kind, &js_to_json(value)?).map_err(err)
    }

    fn refused(&self, value: &JsValue) -> JsValue {
        let value = host::js_text(value).unwrap_or_default();
        err(format!("rumble: `{}` can't hold {value}", self.meta.name))
    }
}
