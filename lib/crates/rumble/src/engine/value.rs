//! Conversions between Toasty values, JSON and GraphQL values.

use async_graphql::Value as Gql;
use serde_json::{Number, Value as Json};
use toasty_core::stmt::{Type, Value};

use crate::engine::Error;
use crate::engine::meta::ScalarKind;

use text::TextType;

pub(crate) mod decimal;
pub(crate) mod text;
pub use text::hex;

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
        // a `numeric` of whole numbers
        (Value::String(s), ScalarKind::BigInt) => {
            s.parse().map_or_else(|_| Json::String(s.clone()), |n: i64| big_int(n.into()))
        }
        (Value::String(s), ScalarKind::Float | ScalarKind::Int) => s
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
        Value::String(s) if kind == ScalarKind::Decimal => return no_number_for(!decimal::is_number(s), s),
        Value::String(s) if kind == ScalarKind::BigInt && !is_whole(s) => {
            return Err(Error::new(format!("{s} is not a whole number")));
        }
        Value::String(s) if kind == ScalarKind::Float => s.parse().unwrap_or(0.0),
        _ => return Ok(()),
    };

    no_number_for(!number.is_finite(), number)
}

fn no_number_for(is_missing: bool, number: impl std::fmt::Display) -> Result<(), Error> {
    if is_missing { Err(Error::new(format!("GraphQL has no number for {number}"))) } else { Ok(()) }
}

/// Whether `text` is a whole number, of any size.
pub(crate) fn is_whole(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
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
        (Value::String(s), ScalarKind::Id | ScalarKind::String | ScalarKind::Decimal) => Gql::String(s.clone()),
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
        ty if let Some(text_type) = TextType::of(ty) => text::parse(ty, text_type, json)?,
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
    value.to_i64().map(i128::from).or_else(|| value.to_u64().map(i128::from))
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

#[cfg(test)]
mod tests {
    use serde_json::json;
    use toasty_core::stmt::ValueRecord;

    use super::*;

    fn text(s: &str) -> Value {
        Value::String(s.to_owned())
    }

    #[test]
    fn columns_are_read_as_what_they_hold() {
        for (value, kind, expected) in [
            (Value::I64(7), ScalarKind::Id, json!("7")),
            (text("7"), ScalarKind::Id, json!("7")),
            (text("0.10"), ScalarKind::Float, json!(0.1)),
            (text("NaN"), ScalarKind::Float, json!("NaN")),
            (text("12345678901234567.890"), ScalarKind::Decimal, json!("12345678901234567.890")),
            (text("7"), ScalarKind::BigInt, json!(7)),
            (text("12345678901234567890"), ScalarKind::BigInt, json!("12345678901234567890")),
            (text(r#"{"a":1}"#), ScalarKind::Json, json!({ "a": 1 })),
            (text("no json"), ScalarKind::Json, json!("no json")),
            (text("2024-03-01T12:30:00.123456Z"), ScalarKind::DateTime, json!("2024-03-01T12:30:00.123Z")),
            // nothing to shorten: no fraction, or no offset
            (text("2024-03-01T12:30:00Z"), ScalarKind::DateTime, json!("2024-03-01T12:30:00Z")),
            (text("2024-03-01T12:30:00.1234567"), ScalarKind::DateTime, json!("2024-03-01T12:30:00.1234567")),
            (text("infinity"), ScalarKind::DateTime, json!("infinity")),
            (Value::Bytes(vec![0, 255]), ScalarKind::String, json!("AP8=")),
            (Value::List(vec![Value::I64(1), Value::Null]), ScalarKind::Id, json!(["1", null])),
        ] {
            assert_eq!(to_json_as(&value, kind), expected, "{value:?} as {kind:?}");
        }
    }

    #[test]
    fn integers_javascript_would_round_are_text() {
        let max = 9_007_199_254_740_991_i64;
        for (n, expected) in [
            (max, json!(max)),
            (-max, json!(-max)),
            (max + 1, json!("9007199254740992")),
            (-max - 1, json!("-9007199254740992")),
        ] {
            assert_eq!(to_json_as(&Value::I64(n), ScalarKind::BigInt), expected);
        }

        assert_eq!(to_json_as(&Value::U64(u64::MAX), ScalarKind::BigInt), json!("18446744073709551615"));
    }

    #[test]
    fn numbers_graphql_has_no_form_for_are_errors() {
        for value in [
            Value::F64(f64::NAN),
            Value::F32(f32::INFINITY),
            text("-Infinity"),
            Value::List(vec![Value::F64(1.0), Value::F64(f64::NEG_INFINITY)]),
        ] {
            assert!(to_gql_as(&value, ScalarKind::Float).is_err(), "{value:?}");
        }

        for (value, kind) in
            [("NaN", ScalarKind::Decimal), ("-Infinity", ScalarKind::Decimal), ("1.5", ScalarKind::BigInt)]
        {
            assert!(to_gql_as(&text(value), kind).is_err(), "{value} as {kind:?}");
        }

        for (value, kind) in [
            (Value::F64(f64::MAX), ScalarKind::Float),
            (text("1.5"), ScalarKind::Float),
            (text(&"9".repeat(400)), ScalarKind::Decimal),
            (text("-12345678901234567890"), ScalarKind::BigInt),
            // names, not numbers
            (text("NaN"), ScalarKind::String),
            (text("Infinity"), ScalarKind::Id),
        ] {
            assert!(to_gql_as(&value, kind).is_ok(), "{value:?} as {kind:?}");
        }

        assert_eq!(to_gql_as(&Value::Null, ScalarKind::Float).unwrap(), Gql::Null);
    }

    #[test]
    fn only_lists_have_null_items() {
        assert!(has_null_item(&Value::List(vec![Value::I64(1), Value::Null])));
        assert!(!has_null_item(&Value::List(vec![Value::I64(1)])));
        assert!(!has_null_item(&Value::List(vec![])));
        assert!(!has_null_item(&Value::Null));
    }

    #[test]
    fn a_real_is_as_short_as_postgres_writes_it() {
        for (n, expected) in [
            // shorter ones above and below what is stored
            (0.1, 0.1),
            (0.3, 0.3),
            (0.7, 0.7),
            (16_777_216.0, 16_777_216.0),
            // the number ending in 0 is right between two
            (36_777_448.0, 36_777_448.0),
            (33_554_472.0, 33_554_472.0),
            // the next below a power of two is nearer than the next above
            (33_554_432.0, 33_554_432.0),
            (f32::MAX, 3.402_823_5e38),
            (f32::from_bits(1), 1e-45),
            (-0.1, -0.1),
            (0.0, 0.0),
        ] {
            assert_eq!(real(n), expected, "{n}");
        }
    }

    #[test]
    fn whole_numbers_fit_or_are_refused() {
        for (ty, json, expected) in [
            (Type::I16, json!(32767), Some(Value::I16(32767))),
            (Type::I16, json!(32768), None),
            (Type::I32, json!("-5"), Some(Value::I32(-5))),
            (Type::I64, json!("9223372036854775807"), Some(Value::I64(i64::MAX))),
            (Type::I64, json!("9223372036854775808"), None),
            (Type::I32, json!(2.0), Some(Value::I32(2))),
            (Type::I32, json!(2.5), None),
            (Type::U8, json!(-1), None),
            (Type::I32, json!(true), None),
            (Type::I32, Json::Null, Some(Value::Null)),
        ] {
            assert_eq!(from_json(&ty, &json).ok(), expected, "{json} as {ty:?}");
        }
    }

    #[test]
    fn floats_json_only_has_as_text_are_read() {
        for (text, expected) in [("Infinity", f64::INFINITY), ("-Infinity", f64::NEG_INFINITY)] {
            assert_eq!(from_json(&Type::F64, &json!(text)).unwrap(), Value::F64(expected));
        }

        let Value::F64(nan) = from_json(&Type::F64, &json!("NaN")).unwrap() else { panic!("no float") };
        assert!(nan.is_nan());
        assert!(from_json(&Type::F64, &json!("1.5")).is_err());
    }

    #[test]
    fn a_key_in_newtypes_is_what_they_hold() {
        let record = |fields: Vec<Value>| Value::Record(ValueRecord::from_vec(fields));
        assert_eq!(key_to_json(&record(vec![record(vec![Value::I64(5)])])), json!(5));
        assert_eq!(key_to_json(&record(vec![Value::I64(1), text("a")])), json!([1, "a"]));
        assert_eq!(key_to_json(&text("a")), json!("a"));
    }
}
