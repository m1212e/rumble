//! Conversions between Toasty values, JSON and GraphQL values.

use async_graphql::Value as Gql;
use serde_json::{Number, Value as Json};
use toasty_core::stmt::{Type, Value};

use crate::Error;
use crate::meta::ScalarKind;

pub(crate) mod text;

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
        (Value::I64(_) | Value::U64(_), ScalarKind::BigInt) => big_int(to_json(value)),
        (Value::String(s), ScalarKind::Float | ScalarKind::Int | ScalarKind::BigInt) => s
            .parse::<f64>()
            .ok()
            .and_then(Number::from_f64)
            .map(Json::Number)
            .unwrap_or_else(|| Json::String(s.clone())),
        (Value::String(s), ScalarKind::DateTime) => Json::String(millis(s)),
        _ => match text::text(value) {
            None => to_json(value),
            Some(at) if kind == ScalarKind::DateTime => {
                Json::String(text::instant(&at).map_or(at, |at| format!("{at:.3}")))
            }
            Some(text) if kind == ScalarKind::Float => to_json_as(&Value::String(text), kind),
            Some(text) => Json::String(text),
        },
    }
}

/// The largest integer whose neighbors all have a number of their own in
/// JavaScript.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// What the API shows for a 64 bit integer: a number, or text where the numbers
/// of JavaScript would round it. Arguments take both.
pub(crate) fn big_int(json: Json) -> Json {
    let size = json.as_u64().or_else(|| json.as_i64().map(i64::unsigned_abs));
    if size.is_some_and(|size| size > MAX_SAFE_INTEGER) { Json::String(json.to_string()) } else { json }
}

/// Text that Postgres can hold, or why it can't.
pub(crate) fn storable(text: &str) -> Result<&str, Error> {
    if text.contains('\0') { Err(Error::bad_request("text can't contain a NUL character")) } else { Ok(text) }
}

/// Whether an item of a list is null, which the API's lists can't have. Postgres
/// has no way to forbid it.
pub(crate) fn has_null_item(value: &Value) -> bool {
    matches!(value, Value::List(items) if items.iter().any(Value::is_null))
}

/// Refuses numbers that GraphQL has no form for: a client gets the value or an
/// error, never something else.
fn representable(value: &Value, kind: ScalarKind) -> Result<(), Error> {
    let number = match value {
        Value::List(items) => return items.iter().try_for_each(|item| representable(item, kind)),
        Value::F32(n) => f64::from(*n),
        Value::F64(n) => *n,
        Value::String(s) if kind == ScalarKind::Float => s.parse().unwrap_or(0.0),
        other if kind == ScalarKind::Float => text::text(other).and_then(|text| text.parse().ok()).unwrap_or(0.0),
        _ => return Ok(()),
    };

    if number.is_finite() { Ok(()) } else { Err(Error::new(format!("GraphQL has no number for {number}"))) }
}

/// A `real` as the shortest number that is nearer to it than to every other
/// `real`, which is how Postgres writes it. The shortest that reads back as the
/// same may be right between two: 36777450 for 36777448.
pub fn real(n: f32) -> f64 {
    let exact = f64::from(n);
    let reach = |other: f32| (f64::from(other) - exact).abs() / 2.0;
    let (below, above) = (reach(n.next_down()), reach(n.next_up()));
    let is_nearest = |x: &f64| *x as f32 == n && if *x < exact { exact - x < below } else { x - exact < above };

    let shortened = (0..9).filter_map(|digits| format!("{n:.digits$e}").parse().ok());
    shortened.into_iter().find(is_nearest).unwrap_or(exact)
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
        (Type::F32 | Type::F64, ScalarKind::Id, Json::String(s)) => {
            let bad = || Error::new(format!("`{s}` is not a valid id"));
            from_json(ty, &s.parse::<f64>().map_err(|_| bad())?.into()).map_err(|_| bad())
        }
        // ids arrive as strings, also for integer keys
        (ty, ScalarKind::Id, Json::String(s)) if *ty != Type::String => {
            from_json(ty, json).map_err(|_| Error::new(format!("`{s}` is not a valid id")))
        }
        _ => from_json(ty, json),
    }
}

/// A Toasty value as JSON, for hosts and custom resolvers.
pub fn to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        // 0.1 and not 0.10000000149011612
        Value::F32(n) => Number::from_f64(real(*n)).map(Json::Number).unwrap_or(Json::Null),
        Value::F64(n) => Number::from_f64(*n).map(Json::Number).unwrap_or(Json::Null),
        Value::String(s) => Json::String(s.clone()),
        Value::List(items) => Json::Array(items.iter().map(to_json).collect()),
        Value::Record(r) => Json::Array(r.fields.iter().map(to_json).collect()),
        other => match integer(other).and_then(Number::from_i128) {
            Some(n) => Json::Number(n),
            None => Json::String(text::text(other).unwrap_or_else(|| format!("{other:?}"))),
        },
    }
}

/// The value of a key column as JSON, taken out of its newtypes.
pub fn key_to_json(value: &Value) -> Json {
    match value {
        Value::Record(record) if record.fields.len() == 1 => key_to_json(&record.fields[0]),
        value => to_json(value),
    }
}

/// A Toasty value read as `kind` as a GraphQL output value, without a
/// JSON detour for the common column types. An error when GraphQL can't show it.
pub fn to_gql_as(value: &Value, kind: ScalarKind) -> Result<Gql, Error> {
    if value.is_null() {
        return Ok(Gql::Null);
    }

    representable(value, kind)?;
    Ok(shown(value, kind))
}

fn shown(value: &Value, kind: ScalarKind) -> Gql {
    match (value, kind) {
        (Value::Null, _) => Gql::Null,
        (Value::String(s), ScalarKind::Id | ScalarKind::String) => Gql::String(s.clone()),
        (Value::Bool(b), _) => Gql::Boolean(*b),
        (Value::I32(n), ScalarKind::Int) => Gql::Number((*n).into()),
        (Value::I64(n), ScalarKind::Int) => Gql::Number((*n).into()),
        (Value::List(items), _) => Gql::List(items.iter().map(|v| shown(v, kind)).collect()),
        _ => Gql::from_json(to_json_as(value, kind)).unwrap_or(Gql::Null),
    }
}

/// JSON as a GraphQL output value.
pub(crate) fn json_to_gql(json: Json) -> Result<Gql, Error> {
    Gql::from_json(json).map_err(|e| Error::new(e.to_string()))
}

/// A JSON value as a Toasty value of type `ty`.
pub fn from_json(ty: &Type, json: &Json) -> Result<Value, Error> {
    let bad = || Error::new(format!("expected a value of type {ty:?}, got {json}"));
    if json.is_null() {
        return Ok(Value::Null);
    }

    Ok(match ty {
        Type::String => match json {
            Json::String(s) => Value::String(storable(s)?.to_owned()),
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
        ty if text::is_text_only(ty) => text::parse(ty, json)?,
        _ => return Err(Error::new(format!("unsupported column type {ty:?}"))),
    })
}

/// [`from_json`] taking the value, so strings move instead of being copied.
pub fn from_json_owned(ty: &Type, json: Json) -> Result<Value, Error> {
    match (ty, json) {
        (_, Json::Null) => Ok(Value::Null),
        (Type::String, Json::String(s)) => Ok(Value::String(s)),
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

/// A whole number, `None` for one `T` can't hold and for a fraction.
fn int<T: TryFrom<i128>>(json: &Json) -> Option<T> {
    let n = match json {
        Json::Number(n) => n.as_i128().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i128))?,
        Json::String(s) => s.parse().ok()?,
        _ => return None,
    };

    T::try_from(n).ok()
}
