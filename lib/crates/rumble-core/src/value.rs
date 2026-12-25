//! Conversions between Toasty values, JSON and GraphQL values.

use async_graphql::Value as Gql;
use serde_json::{Number, Value as Json};
use toasty_core::stmt::{Type, Value};

use crate::Error;
use crate::meta::ScalarKind;

/// A column value as JSON, read as `kind`: JSON documents and numeric text
/// arrive as strings from the database.
pub fn to_json_as(value: &Value, kind: ScalarKind) -> Json {
    match (value, kind) {
        (Value::List(items), _) => Json::Array(items.iter().map(|v| to_json_as(v, kind)).collect()),
        (Value::Null, _) => Json::Null,
        (Value::String(s), ScalarKind::Id) => Json::String(s.clone()),
        (other, ScalarKind::Id) => match to_json(other) {
            Json::String(s) => Json::String(s),
            json => Json::String(json.to_string()),
        },
        (Value::String(s), ScalarKind::Json) => serde_json::from_str(s).unwrap_or_else(|_| Json::String(s.clone())),
        (Value::String(s), ScalarKind::Float | ScalarKind::Int | ScalarKind::BigInt) => s
            .parse::<f64>()
            .ok()
            .and_then(Number::from_f64)
            .map(Json::Number)
            .unwrap_or_else(|| Json::String(s.clone())),
        (Value::String(s), ScalarKind::DateTime) => Json::String(millis(s)),
        _ => to_json(value),
    }
}

/// An ISO timestamp in milliseconds, the precision of the API; the engine
/// keeps the microseconds of the database.
fn millis(iso: &str) -> String {
    match iso.len().checked_sub(8).and_then(|at| iso.get(at..)) {
        Some(end) if end.starts_with('.') && end.ends_with('Z') => format!("{}Z", &iso[..iso.len() - 4]),
        _ => iso.to_owned(),
    }
}

/// A JSON value as a column value of type `ty`, read as `kind`.
pub fn from_json_as(ty: &Type, kind: ScalarKind, json: &Json) -> Result<Value, Error> {
    match (ty, kind, json) {
        (_, _, Json::Null) => Ok(Value::Null),
        (Type::List(inner), _, Json::Array(items)) => {
            Ok(Value::List(items.iter().map(|i| from_json_as(inner, kind, i)).collect::<Result<_, _>>()?))
        }
        (Type::String, ScalarKind::Json, _) => Ok(Value::String(json.to_string())),
        // ids arrive as strings, also for integer keys
        (ty, ScalarKind::Id, Json::String(s)) if *ty != Type::String && *ty != Type::Uuid => {
            from_json(ty, json).map_err(|_| Error::new(format!("`{s}` is not a valid id")))
        }
        _ => from_json(ty, json),
    }
}

/// A GraphQL input value as a column value.
pub fn from_gql_as(ty: &Type, kind: ScalarKind, value: &Gql) -> Result<Value, Error> {
    let json = value.clone().into_json().map_err(|e| Error::new(e.to_string()))?;
    from_json_as(ty, kind, &json)
}

/// A Toasty value as JSON, for hosts and custom resolvers.
pub fn to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::I8(n) => Json::Number((*n).into()),
        Value::I16(n) => Json::Number((*n).into()),
        Value::I32(n) => Json::Number((*n).into()),
        Value::I64(n) => Json::Number((*n).into()),
        Value::U8(n) => Json::Number((*n).into()),
        Value::U16(n) => Json::Number((*n).into()),
        Value::U32(n) => Json::Number((*n).into()),
        Value::U64(n) => Json::Number((*n).into()),
        // the shortest text that means this `f32`: 0.1 and not 0.10000000149011612
        Value::F32(n) => n.to_string().parse().ok().and_then(Number::from_f64).map(Json::Number).unwrap_or(Json::Null),
        Value::F64(n) => Number::from_f64(*n).map(Json::Number).unwrap_or(Json::Null),
        Value::String(s) => Json::String(s.clone()),
        Value::List(items) => Json::Array(items.iter().map(to_json).collect()),
        Value::Record(r) => Json::Array(r.fields.iter().map(to_json).collect()),
        other => Json::String(format!("{other:?}")),
    }
}

/// A Toasty value read as `kind` as a GraphQL output value, without a
/// JSON detour for the common column types.
pub fn to_gql_as(value: &Value, kind: ScalarKind) -> Gql {
    match (value, kind) {
        (Value::Null, _) => Gql::Null,
        (Value::String(s), ScalarKind::Id | ScalarKind::String) => Gql::String(s.clone()),
        (Value::Bool(b), _) => Gql::Boolean(*b),
        (Value::I32(n), ScalarKind::Int) => Gql::Number((*n).into()),
        (Value::I64(n), ScalarKind::Int) => Gql::Number((*n).into()),
        (Value::List(items), _) => Gql::List(items.iter().map(|v| to_gql_as(v, kind)).collect()),
        _ => Gql::from_json(to_json_as(value, kind)).unwrap_or(Gql::Null),
    }
}

/// A Toasty value as a GraphQL output value.
pub fn to_gql(value: &Value) -> Gql {
    match value {
        Value::Null => Gql::Null,
        Value::Bool(b) => Gql::Boolean(*b),
        Value::String(s) => Gql::String(s.clone()),
        other => Gql::from_json(to_json(other)).unwrap_or(Gql::Null),
    }
}

/// A JSON value as a Toasty value of type `ty`.
pub fn from_json(ty: &Type, json: &Json) -> Result<Value, Error> {
    let bad = || Error::new(format!("expected a value of type {ty:?}, got {json}"));
    if json.is_null() {
        return Ok(Value::Null);
    }

    Ok(match ty {
        Type::String | Type::Uuid => match json {
            Json::String(s) => Value::String(s.clone()),
            Json::Number(n) => Value::String(n.to_string()),
            Json::Bool(b) => Value::String(b.to_string()),
            _ => return Err(bad()),
        },
        Type::Bool => Value::Bool(json.as_bool().ok_or_else(bad)?),
        Type::I8 => Value::I8(int(json).ok_or_else(bad)?),
        Type::I16 => Value::I16(int(json).ok_or_else(bad)?),
        Type::I32 => Value::I32(int(json).ok_or_else(bad)?),
        Type::I64 => Value::I64(int(json).ok_or_else(bad)?),
        Type::U8 => Value::U8(int(json).ok_or_else(bad)?),
        Type::U16 => Value::U16(int(json).ok_or_else(bad)?),
        Type::U32 => Value::U32(int(json).ok_or_else(bad)?),
        Type::U64 => Value::U64(int(json).ok_or_else(bad)?),
        Type::F32 => Value::F32(float(json).ok_or_else(bad)? as f32),
        Type::F64 => Value::F64(float(json).ok_or_else(bad)?),
        Type::List(inner) => match json {
            Json::Array(items) => Value::List(items.iter().map(|i| from_json(inner, i)).collect::<Result<_, _>>()?),
            _ => return Err(bad()),
        },
        _ => return Err(Error::new(format!("unsupported column type {ty:?}"))),
    })
}

/// [`from_json`] taking the value, so strings move instead of being copied.
pub fn from_json_owned(ty: &Type, json: Json) -> Result<Value, Error> {
    match (ty, json) {
        (_, Json::Null) => Ok(Value::Null),
        (Type::String | Type::Uuid, Json::String(s)) => Ok(Value::String(s)),
        (Type::List(inner), Json::Array(items)) => {
            Ok(Value::List(items.into_iter().map(|i| from_json_owned(inner, i)).collect::<Result<_, _>>()?))
        }
        (ty, json) => from_json(ty, &json),
    }
}

/// A number, or one of those JSON only has as text.
fn float(json: &Json) -> Option<f64> {
    match json.as_str() {
        Some("NaN") => Some(f64::NAN),
        Some("Infinity") => Some(f64::INFINITY),
        Some("-Infinity") => Some(f64::NEG_INFINITY),
        _ => json.as_f64(),
    }
}

/// The number an integer value holds, whatever its width.
pub(crate) fn integer(value: &Value) -> Option<i128> {
    Some(match value {
        Value::I8(n) => (*n).into(),
        Value::I16(n) => (*n).into(),
        Value::I32(n) => (*n).into(),
        Value::I64(n) => (*n).into(),
        Value::U8(n) => (*n).into(),
        Value::U16(n) => (*n).into(),
        Value::U32(n) => (*n).into(),
        Value::U64(n) => (*n).into(),
        _ => return None,
    })
}

/// A whole number, `None` for one `T` can't hold. Fractions are cut off.
fn int<T: TryFrom<i128>>(json: &Json) -> Option<T> {
    let n = match json {
        Json::Number(n) => n.as_i128().or_else(|| n.as_f64().map(|f| f as i128))?,
        Json::String(s) => s.parse().ok()?,
        _ => return None,
    };

    T::try_from(n).ok()
}

/// A GraphQL input value as a Toasty value of type `ty`.
pub fn from_gql(ty: &Type, value: &Gql) -> Result<Value, Error> {
    let json = value.clone().into_json().map_err(|e| Error::new(e.to_string()))?;
    from_json(ty, &json)
}
