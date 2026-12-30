//! Columns and their values.

use std::sync::Arc;

use toasty_core::schema::app::{Field, ModelId};
use toasty_core::stmt::{self, Path, Type, Value};

use super::{Meta, ScalarKind};
use crate::engine::types::{Codec, ScalarType};
use crate::engine::{Error, ErrorCode, time_text};

#[derive(Debug, Clone)]
pub struct ColumnMeta {
    /// Index of the field in the Toasty model.
    pub index: usize,

    pub name: String,

    /// What it is called where a struct is a JSON document.
    pub document_key: String,

    pub ty: Type,
    pub kind: ScalarKind,

    /// The host's scalar the API shows instead of `kind`, for every item of a
    /// list. `parse` makes what the database holds of a client's value, and
    /// `serialize` what clients get of that.
    pub scalar: Option<Arc<ScalarType>>,

    /// How many newtypes (`struct Email(String)`) are around the value. `ty`
    /// and `kind` are those of the value inside; Toasty has a record of one
    /// field per newtype around it.
    pub wrapped: usize,

    /// Holds an array of `kind`.
    pub list: bool,

    /// Plain text that fuzzy search can look at.
    pub text: bool,

    /// A `uuid` in the database, whose values are text here.
    pub uuid: bool,

    /// Holds times with microseconds, of which clients see the milliseconds.
    pub finer_than_clients_see: bool,

    pub nullable: bool,
    pub primary_key: bool,
}

impl ColumnMeta {
    /// The one column of a field.
    pub(super) fn new(field: &Field, name: String, ty: Type, kind: ScalarKind) -> Self {
        Self {
            index: field.id.index,
            name,
            document_key: field.name.app.clone().unwrap_or_default(),
            ty,
            kind,
            scalar: None,
            wrapped: 0,
            list: false,
            text: false,
            uuid: false,
            finer_than_clients_see: false,
            nullable: field.nullable,
            primary_key: field.primary_key,
        }
    }

    /// The type of the column, or of its items when it holds a list.
    pub fn item_type(&self) -> &Type {
        item_type(&self.ty)
    }

    /// Whether Toasty has a record for the value: a newtype, or an embedded
    /// type of several values.
    pub(crate) fn is_embedded(&self) -> bool {
        self.wrapped > 0 || (matches!(self.kind, ScalarKind::Embedded(_)) && !self.list)
    }

    /// The path to the value from the `model` that has the column.
    pub fn path(&self, model: ModelId) -> Path {
        self.path_from(Path::model(model))
    }

    /// The path to the value from the path to what has the column.
    pub(crate) fn path_from(&self, mut parent: Path) -> Path {
        parent.projection.push(self.index);
        (0..self.wrapped).for_each(|_| parent.projection.push(0));
        parent
    }

    /// The value inside of its newtypes.
    pub(crate) fn unwrap<'v>(&self, value: &'v Value) -> &'v Value {
        (0..self.wrapped).fold(value, |value, _| match value {
            Value::Record(record) => &record.fields[0],
            other => other,
        })
    }

    fn wrap(&self, value: Value) -> Value {
        if value.is_null() {
            return value;
        }

        (0..self.wrapped).fold(value, |value, _| Value::Record(stmt::ValueRecord::from_vec(vec![value])))
    }

    /// The name of its GraphQL type, or that of its items.
    pub(crate) fn type_name<'a>(&'a self, meta: &'a Meta) -> &'a str {
        match &self.scalar {
            Some(scalar) => &scalar.name,
            None => meta.type_name(self.kind),
        }
    }

    /// The value as JSON, the way the API shows it: JSON documents parsed,
    /// embedded structs as objects, the host's scalars serialized, everything
    /// else as is.
    pub fn to_json(&self, meta: &Meta, value: &Value) -> Result<serde_json::Value, Error> {
        let value = self.unwrap(value);
        let one = |value: &Value| match self.kind {
            _ if value.is_null() => Ok(serde_json::Value::Null),
            ScalarKind::Embedded(i) => meta.embedded[i].to_json(meta, value),
            ScalarKind::Enum(i) => Ok(meta.enums[i].to_json(value)),
            kind => convert(
                self.scalar.as_ref().and_then(|s| s.serialize.as_ref()),
                crate::engine::value::to_json_as(value, kind),
            ),
        };

        match value {
            Value::List(items) => items.iter().map(one).collect(),
            value => one(value),
        }
    }

    /// A client's value as one of this column.
    pub(crate) fn client_value(&self, meta: &Meta, json: serde_json::Value) -> Result<Value, Error> {
        Ok(self.wrap(self.client_operand(meta, json)?))
    }

    /// A client's value to compare what is at [`path`](Self::path) with.
    pub(crate) fn client_operand(&self, meta: &Meta, json: serde_json::Value) -> Result<Value, Error> {
        let parse = self.scalar.as_ref().and_then(|s| s.parse.as_ref());
        let one = |json| match (self.kind, json) {
            (ScalarKind::DateTime, serde_json::Value::String(text)) => {
                let text = time_text::in_utc(&text).unwrap_or(text);
                Ok(serde_json::Value::String(time_text::for_postgres(text)))
            }
            (ScalarKind::Date, serde_json::Value::String(text)) => {
                Ok(serde_json::Value::String(time_text::for_postgres(text)))
            }
            (_, serde_json::Value::String(text)) if self.uuid && parse.is_none() && !is_uuid(&text) => {
                Err(Error::bad_request(format!("\"{text}\" is not a uuid")))
            }
            (ScalarKind::Decimal, json) if parse.is_none() && !json.is_null() => {
                crate::engine::value::decimal::read(&json).map(serde_json::Value::String)
            }
            // a `numeric` of whole numbers: no type of Rust checks them
            (ScalarKind::BigInt, json) if *self.item_type() == Type::String && !json.is_null() => {
                let text = json.as_str().map_or_else(|| json.to_string(), str::to_owned);
                match crate::engine::value::is_whole(&text) {
                    true => Ok(serde_json::Value::String(text)),
                    false => Err(Error::bad_request(format!("{json} is not a whole number"))),
                }
            }
            (_, json) => convert(parse, json),
        };

        let stored = match json {
            serde_json::Value::Array(items) if self.list => items.into_iter().map(one).collect::<Result<_, _>>()?,
            // GraphQL reads a single value as a list of one
            json if self.list && !json.is_null() => serde_json::Value::Array(vec![one(json)?]),
            json => one(json)?,
        };

        let value = self.operand(meta, &stored).map_err(|e| match e.code() {
            None if !e.is_internal() => e.with_code(ErrorCode::BadRequest),
            _ => e,
        })?;

        if fits_postgres(&value) { Ok(value) } else { Err(Error::bad_request(format!("{stored} is too large"))) }
    }

    /// A JSON value as a value of this column.
    pub fn from_json(&self, meta: &Meta, json: &serde_json::Value) -> Result<Value, Error> {
        Ok(self.wrap(self.operand(meta, json)?))
    }

    /// A JSON value to compare what is at [`path`](Self::path) with.
    pub(crate) fn operand(&self, meta: &Meta, json: &serde_json::Value) -> Result<Value, Error> {
        match self.kind {
            _ if json.is_null() => Ok(Value::Null),
            ScalarKind::Embedded(_) => {
                Err(Error::new(format!("`{}` holds several values: it can't be set or compared as one", self.name)))
            }
            ScalarKind::Enum(i) if !meta.enums[i].stored.is_empty() => meta.enums[i].parse(json),
            kind => {
                if let ScalarKind::Enum(i) = kind {
                    meta.enums[i].check(json)?;
                }

                crate::engine::value::from_json_as(&self.ty, kind, json)
            }
        }
    }

    /// The value from what the planner's SQL returns for it.
    pub(crate) fn read_planned(&self, meta: &Meta, json: serde_json::Value) -> Result<Value, Error> {
        let value = match self.kind {
            _ if json.is_null() => Value::Null,
            ScalarKind::Embedded(i) => match json {
                serde_json::Value::Array(items) if self.list => Value::List(
                    items
                        .into_iter()
                        .map(|item| meta.embedded[i].read_planned(meta, item))
                        .collect::<Result<_, _>>()?,
                ),
                json => meta.embedded[i].read_planned(meta, json)?,
            },
            _ => crate::engine::value::from_json_owned(&self.ty, json)?,
        };

        Ok(self.wrap(value))
    }
}

/// The type of the items of a list, or `ty` itself.
pub(super) fn item_type(ty: &Type) -> &Type {
    match ty {
        Type::List(item) => item,
        ty => ty,
    }
}

/// `json` through the codec of a scalar, if it has one. No codec sees nulls.
fn convert(codec: Option<&Codec>, json: serde_json::Value) -> Result<serde_json::Value, Error> {
    match codec {
        Some(codec) if !json.is_null() => codec(json),
        _ => Ok(json),
    }
}

/// Whether the largest integer type of Postgres holds `value`.
fn fits_postgres(value: &Value) -> bool {
    match value {
        Value::U64(n) => i64::try_from(*n).is_ok(),
        Value::List(items) => items.iter().all(fits_postgres),
        _ => true,
    }
}

/// Whether Postgres reads `text` as a uuid: 32 digits, in braces or not, with
/// hyphens after any four of them. The uuid crate reads other forms.
fn is_uuid(text: &str) -> bool {
    let inside = text.strip_prefix('{').and_then(|text| text.strip_suffix('}')).unwrap_or(text);
    let mut digits = 0;
    let mut after_hyphen = true;
    for c in inside.chars() {
        match c {
            '-' if digits % 4 == 0 && !after_hyphen => after_hyphen = true,
            c if c.is_ascii_hexdigit() => {
                digits += 1;
                after_hyphen = false;
            }
            _ => return false,
        }
    }

    digits == 32 && !after_hyphen
}
