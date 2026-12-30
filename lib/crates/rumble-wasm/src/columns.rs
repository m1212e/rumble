//! Column values on their way between the engine and resolvers. JavaScript gets
//! what Drizzle's types promise: a `Date` for a timestamp, a bigint, the text
//! of a numeric, or what the `fromDriver` of a custom type makes of it.

mod from_js;
mod to_js;

use std::collections::HashMap;
use std::rc::Rc;

use js_sys::{Array, Date, Function, JsString, Reflect};
use rumble::engine::loader::{Assignments, Row};
use rumble::engine::meta::{ColumnMeta, Meta, ScalarKind};
use serde::Deserialize;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Type};
use wasm_bindgen::prelude::*;

use crate::catalog::Catalog;
use crate::convert::js_to_json;
use crate::errors::{err, rumble_err, setup_error};
use crate::js::{self, Js};
use from_js::Encoding;
use to_js::{Convert, Form};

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
                    rumble_err(rumble::engine::Error::new(format!("unknown column `{name}` on `{table}`")))
                })?;

                Ok((column.meta.index, Expr::Value(column.value(&value)?)))
            })
            .collect()
    }

    /// The keys of the rows a resolver returned: rows, or primary key values.
    /// The engine reads the rows itself.
    pub(crate) fn keys(&self, model: ModelId, list: bool, result: &JsValue) -> Result<serde_json::Value, JsValue> {
        if result.is_null_or_undefined() {
            return Ok(serde_json::Value::Null);
        }

        match result.dyn_ref::<Array>() {
            Some(rows) if list => rows.iter().map(|row| self.key(model, &row)).collect(),
            _ => self.key(model, result),
        }
    }

    fn key(&self, model: ModelId, row: &JsValue) -> Result<serde_json::Value, JsValue> {
        let columns: Vec<_> = self.of(model).iter().filter(|c| c.meta.primary_key).collect();
        let json = |column: &Column, value: &JsValue| Ok(rumble::engine::value::to_json(&column.value(value)?));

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
        values.map(|(column, value)| Ok(rumble::engine::value::to_json(&column.value(&value)?))).collect()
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
}
