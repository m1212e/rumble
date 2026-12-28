//! Column values on their way between the engine and resolvers. JavaScript gets
//! what Drizzle's types promise: a `Date` for a timestamp, a bigint, the text
//! of a numeric, or what the `fromDriver` of a custom type makes of it.

use std::collections::HashMap;
use std::io::Write;
use std::rc::Rc;

use js_sys::{Array, BigInt, Date, Function, JsString, Reflect, Uint8Array};
use rumble_core::loader::{Assignments, Row};
use rumble_core::meta::{ColumnMeta, Meta, ScalarKind};
use serde::Deserialize;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Type, Value};
use wasm_bindgen::prelude::*;

use crate::catalog::Catalog;
use crate::convert::{js_to_json, js_to_text};
use crate::driver::pg_text::{from_hex, postgres_time, to_hex};
use crate::errors::{err, rumble_err, setup_error};
use crate::host;
use crate::js::{self, Js};

/// What the engine needs to know about a column besides the catalog.
#[derive(Deserialize, tsify::Tsify)]
#[serde(rename_all = "camelCase")]
pub struct DrizzleColumn {
    name: String,

    /// Drizzle's name for how the column is read, e.g. `bigint:number`.
    #[tsify(optional)]
    codec: Option<String>,

    /// What Drizzle does to the values of node-postgres for this codec.
    #[tsify(optional, type = "(value: any) => unknown")]
    normalize: Option<Js<Function>>,

    #[tsify(optional, type = "(value: any) => unknown")]
    from_driver: Option<Js<Function>>,

    #[tsify(optional, type = "(value: any) => unknown")]
    to_driver: Option<Js<Function>>,

    /// What `scalar()` returned, for a column that is one of the app's own.
    #[tsify(optional, type = "object")]
    pub(crate) scalar: Option<Js<JsValue>>,

    /// Fills the column when an insert leaves it out: `$defaultFn`.
    #[tsify(optional, type = "() => unknown")]
    on_insert: Option<Js<Function>>,

    /// Fills the column when an update leaves it out: `$onUpdate`.
    #[tsify(optional, type = "() => unknown")]
    on_update: Option<Js<Function>>,
}

/// How a value is written into the JSON that carries rows to JavaScript.
#[derive(Clone, Copy, PartialEq)]
enum Form {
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
enum Convert {
    None,
    Date,
    BigInt,
    Bytes,
    Call(Js<Function>),
}

/// A column with its way from and to JavaScript.
pub(crate) struct Column {
    pub(crate) meta: ColumnMeta,
    key: JsString,

    /// `"name":`
    json_key: String,

    form: Form,
    convert: Convert,
    from_driver: Option<Js<Function>>,
    to_driver: Option<Js<Function>>,
    encoding: Encoding,
    pub(crate) on_insert: Option<Js<Function>>,
    pub(crate) on_update: Option<Js<Function>>,

    /// Equal values are equal text.
    is_exact: bool,
}

/// How the driver value of a write becomes the text of a JSON column.
#[derive(Clone, Copy, PartialEq)]
enum Encoding {
    /// The column holds no JSON.
    Value,

    Json,

    /// A custom type may have written the JSON text itself.
    JsonOrText,
}

/// The columns of every table, in the order of the Drizzle schema.
#[derive(Default)]
pub(crate) struct Columns(HashMap<ModelId, Vec<Rc<Column>>>);

impl Columns {
    pub(crate) fn new(meta: &Meta, catalog: &Catalog, mut drizzle: HashMap<String, Vec<DrizzleColumn>>) -> Self {
        let tables = meta.models().map(|m| {
            let fields = catalog.models.iter().find(|c| c.name == m.name).map_or(&[][..], |c| &c.fields);
            let mut known = drizzle.remove(&m.name).unwrap_or_default();

            let columns = m.columns.iter().map(|c| {
                let ty = fields.iter().find(|f| f.name == c.name).and_then(|f| f.ty.as_deref()).unwrap_or_default();
                let found = known.iter().position(|k| k.name == c.name).map(|at| known.swap_remove(at));
                Rc::new(Column::new(c, ty.trim_end_matches("[]"), found))
            });

            (m.id, columns.collect())
        });

        Self(tables.collect())
    }

    pub(crate) fn of(&self, model: ModelId) -> &[Rc<Column>] {
        self.0.get(&model).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn get(&self, model: ModelId, name: &str) -> Option<&Rc<Column>> {
        self.of(model).iter().find(|c| c.meta.name == name)
    }

    /// Rows of `model` as an array of objects, without their hidden columns.
    ///
    /// They cross as one JSON text, which is much faster than value by value;
    /// only what JSON can't hold is converted afterwards.
    pub(crate) fn rows<'r>(&self, model: ModelId, rows: impl IntoIterator<Item = &'r Row>) -> Result<Array, JsValue> {
        let columns = self.of(model);
        let mut json = vec![b'['];
        let mut conversions = vec![];

        for (at, row) in rows.into_iter().enumerate() {
            json.extend_from_slice(if at == 0 { b"{" } else { b",{" });
            let mut first = true;

            for column in columns.iter().filter(|c| !row.is_hidden(c.meta.index)) {
                if !std::mem::take(&mut first) {
                    json.push(b',');
                }

                json.extend_from_slice(column.json_key.as_bytes());
                if column.write_json(&mut json, &row.values[column.meta.index]) {
                    conversions.push((at as u32, column));
                }
            }

            json.push(b'}');
        }

        json.push(b']');
        let json = std::str::from_utf8(&json).map_err(err)?;
        let rows: Array = js_sys::JSON::parse(json)?.unchecked_into();

        for (at, column) in conversions {
            let row = rows.get(at);
            let value = column.converted(Reflect::get(&row, &column.key)?)?;
            Reflect::set(&row, &column.key, &value)?;
        }

        Ok(rows)
    }

    /// The columns a JS object sets, by field index.
    pub(crate) fn assignments(&self, model: ModelId, table: &str, row: &JsValue) -> Result<Assignments, JsValue> {
        if !row.is_object() || Array::is_array(row) {
            return Err(setup_error(format!("expected the values of a `{table}` row, got {}", js::json_text(row))));
        }

        let given = js::entries(row).into_iter().filter(|(_, value)| !value.is_undefined());

        given
            .map(|(name, value)| {
                let column = self.get(model, &name).ok_or_else(|| {
                    rumble_err(rumble_core::Error::new(format!("unknown column `{name}` on `{table}`")))
                })?;

                Ok((column.meta.index, Expr::Value(column.value(&value)?)))
            })
            .collect()
    }

    /// The keys of the rows a resolver returned: rows, or primary key values.
    /// The engine reads the rows itself.
    pub(crate) fn keys(&self, model: ModelId, list: bool, result: &JsValue) -> Result<serde_json::Value, JsValue> {
        if result.is_null() || result.is_undefined() {
            return Ok(serde_json::Value::Null);
        }

        match result.dyn_ref::<Array>() {
            Some(rows) if list => rows.iter().map(|row| self.key(model, &row)).collect(),
            _ => self.key(model, result),
        }
    }

    fn key(&self, model: ModelId, row: &JsValue) -> Result<serde_json::Value, JsValue> {
        let columns: Vec<_> = self.of(model).iter().filter(|c| c.meta.primary_key).collect();
        let json = |column: &Column, value: &JsValue| Ok(rumble_core::value::to_json(&column.value(value)?));

        if row.is_object() && !Array::is_array(row) && !row.is_instance_of::<Date>() {
            let mut key = serde_json::Map::new();
            for column in columns {
                let value = Reflect::get(row, &column.key)?;
                // the engine names a missing one in its error
                if !value.is_undefined() {
                    key.insert(column.meta.name.clone(), json(column, &value)?);
                }
            }

            return Ok(key.into());
        }

        match columns[..] {
            [column] => json(column, row),
            _ => js_to_json(row),
        }
    }

    /// Whether a value of the primary key of `model` always has the same text.
    /// A `numeric` may come as `1.5` and be held as `1.50`.
    pub(crate) fn has_exact_key(&self, model: ModelId) -> bool {
        self.of(model).iter().filter(|c| c.meta.primary_key).all(|c| c.is_exact)
    }

    /// A primary key an app announces a change of; a list for composite ones.
    pub(crate) fn announced_key(&self, model: ModelId, key: &JsValue) -> Result<serde_json::Value, JsValue> {
        let columns = self.of(model).iter().filter(|c| c.meta.primary_key);
        let given = key.dyn_ref::<Array>().cloned().unwrap_or_else(|| Array::of1(key));
        let values = columns.zip(given.iter());
        values.map(|(column, value)| Ok(rumble_core::value::to_json(&column.value(&value)?))).collect()
    }
}

impl Column {
    /// `ty` is the SQL type of the column, or of its items.
    fn new(meta: &ColumnMeta, ty: &str, drizzle: Option<DrizzleColumn>) -> Self {
        let drizzle = drizzle.unwrap_or(DrizzleColumn {
            name: meta.name.clone(),
            codec: None,
            normalize: None,
            from_driver: None,
            to_driver: None,
            scalar: None,
            on_insert: None,
            on_update: None,
        });

        let codec = drizzle.codec.as_deref().unwrap_or_default();
        let (form, convert) = match codec {
            "date" => (Form::Plain, Convert::Date),
            "timestamp" | "timestamptz" => (Form::Plain, Convert::Date),
            "bigint" | "bigserial" | "numeric:bigint" => (Form::Digits, Convert::BigInt),
            "bigint:number" | "bigserial:number" | "numeric:number" => (Form::Number, Convert::None),
            "bigint:string" => (Form::Digits, Convert::None),
            _ => {
                let (form, convert) = Self::raw(meta, ty);
                (form, drizzle.normalize.map_or(convert, Convert::Call))
            }
        };

        let encoding = match (ty, codec) {
            ("json" | "jsonb", "") => Encoding::JsonOrText,
            ("json" | "jsonb", _) => Encoding::Json,
            _ => Encoding::Value,
        };

        Self {
            key: meta.name.as_str().into(),
            json_key: format!("{}:", serde_json::Value::from(meta.name.as_str())),
            meta: meta.clone(),
            form,
            convert,
            from_driver: drizzle.from_driver,
            to_driver: drizzle.to_driver,
            encoding,
            is_exact: matches!(meta.kind, ScalarKind::Enum(_))
                || matches!(meta.item_type(), Type::Bool | Type::I16 | Type::I32 | Type::I64)
                || ["text", "varchar", "character varying", "uuid"].iter().any(|exact| ty.starts_with(exact)),
            on_insert: drizzle.on_insert,
            on_update: drizzle.on_update,
        }
    }

    /// The value node-postgres gives Drizzle, which its functions start from.
    fn raw(meta: &ColumnMeta, ty: &str) -> (Form, Convert) {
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
    fn write_json(&self, out: &mut Vec<u8>, value: &Value) -> bool {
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
            (Value::F32(n), _) => return self.write_number(out, (*n).into(), rumble_core::value::real(*n)),
            (Value::F64(n), _) => return self.write_number(out, *n, n),
            (other, _) => {
                let _ = write!(out, "{}", rumble_core::value::to_json(other));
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
    fn converted(&self, value: JsValue) -> Result<JsValue, JsValue> {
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

    fn refused(&self, value: &JsValue) -> JsValue {
        let value = host::js_text(value).unwrap_or_default();
        err(format!("rumble: `{}` can't hold {value}", self.meta.name))
    }

    fn is_float(&self) -> bool {
        matches!(self.meta.item_type(), Type::F32 | Type::F64)
    }

    /// A value a resolver writes or filters by, as Drizzle would send it.
    pub(crate) fn value(&self, value: &JsValue) -> Result<Value, JsValue> {
        if value.is_null() || value.is_undefined() {
            return Ok(Value::Null);
        }

        match &self.to_driver {
            Some(to_driver) => self.driver_value(&self.meta.ty, &to_driver.call1(&JsValue::UNDEFINED, value)?),
            None => self.driver_value(&self.meta.ty, value),
        }
    }

    fn driver_value(&self, ty: &Type, value: &JsValue) -> Result<Value, JsValue> {
        if value.is_null() || value.is_undefined() {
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

        if let Some(bytes) = value.dyn_ref::<Uint8Array>() {
            let bytes = bytes.to_vec();
            return Ok(if *ty == Type::Bytes { Value::Bytes(bytes) } else { Value::String(to_hex(&bytes)) });
        }

        // what a custom type writes: Postgres' own text
        if let (Type::Bytes, Some(text)) = (ty, value.as_string()) {
            return from_hex(&text).map(Value::Bytes).ok_or_else(|| self.refused(value));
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

        // only JSON columns hold JSON, though others are read as such
        let kind = if self.meta.kind == ScalarKind::Json { ScalarKind::String } else { self.meta.kind };
        rumble_core::value::from_json_as(ty, kind, &js_to_json(value)?).map_err(err)
    }
}

/// The bytes of a column, from their base64 text.
fn bytes(text: &JsValue) -> Result<JsValue, JsValue> {
    match rumble_core::value::from_json(&Type::Bytes, &js_to_json(text)?).map_err(err)? {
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
