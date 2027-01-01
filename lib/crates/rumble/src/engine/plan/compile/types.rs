//! The types of Postgres, and the values sent for them.

use toasty_core::schema::db;
use toasty_core::stmt::Value;

use crate::engine::plan::{Result, unsupported};
use crate::engine::sql_bridge::quoted;
use crate::engine::value::text;

/// Whether Postgres compares values of this type with patterns itself. It has no
/// `LIKE` for a `uuid`, a `time` or an `inet`, while `citext` has one of its own.
pub(super) fn has_patterns(ty: &db::Type) -> bool {
    match ty {
        db::Type::Text | db::Type::VarChar(_) => true,
        db::Type::Custom(name) => name == "citext",
        _ => false,
    }
}

/// Postgres' name for a type, `None` for one it isn't safe to cast to.
pub(super) fn type_name(ty: &db::Type) -> Option<String> {
    Some(match ty {
        db::Type::Boolean => "bool".into(),
        db::Type::Integer(1 | 2) | db::Type::UnsignedInteger(1) => "int2".into(),
        db::Type::Integer(4) | db::Type::UnsignedInteger(2) => "int4".into(),
        db::Type::Integer(8) | db::Type::UnsignedInteger(4 | 8) => "int8".into(),
        db::Type::Float(4) => "float4".into(),
        db::Type::Float(8) => "float8".into(),
        db::Type::Text | db::Type::VarChar(_) => "text".into(),
        db::Type::Uuid => "uuid".into(),
        // without precision, which would round
        db::Type::Numeric(_) => "numeric".into(),
        db::Type::Timestamp(_) => "timestamptz".into(),
        db::Type::DateTime(_) => "timestamp".into(),
        db::Type::Date => "date".into(),
        db::Type::Time(_) => "time".into(),
        db::Type::Blob | db::Type::Binary(_) => "bytea".into(),
        db::Type::Cidr => "cidr".into(),
        db::Type::Inet => "inet".into(),
        db::Type::MacAddr => "macaddr".into(),
        db::Type::MacAddr8 => "macaddr8".into(),
        db::Type::Enum(e) => quoted(e.name.as_ref()?),
        db::Type::Custom(name) => without_length(name),
        _ => return None,
    })
}

/// The name of a type for values of any length: a cast to `char(3)` cuts what is
/// longer, and `char` alone means `char(1)`.
fn without_length(name: &str) -> String {
    let (before, after) = name.split_once('(').unwrap_or((name, ""));
    let after = after.split_once(')').map_or("", |(_, after)| after);
    match (before.trim_end(), after) {
        ("bit", "") => "varbit".into(),
        ("char" | "character", "") => "bpchar".into(),
        (before, after) => format!("{before}{after}"),
    }
}

/// Text as SQL.
pub(super) fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A value a single column holds, taken out of its newtypes.
pub(super) fn scalar(value: Value) -> Result<Value> {
    match value {
        Value::Record(record) if record.fields.len() == 1 => {
            scalar(record.fields.into_iter().next().unwrap_or_default())
        }
        Value::Record(_) | Value::Object(_) => unsupported("a value of several columns"),
        value => Ok(value),
    }
}

/// A value JSON has no form for, or a list of them, as text for a column of type
/// `ty`: drivers don't know every type, but all know text. `None` for any other.
pub(super) fn in_text(value: &Value, ty: &db::Type) -> Option<Value> {
    match (value, ty) {
        (Value::List(items), db::Type::List(ty)) => {
            let texts: Vec<_> = items.iter().map(|item| in_text(item, ty)).collect();
            let is_known = texts.iter().all(Option::is_none);
            let items = texts.into_iter().zip(items).map(|(text, item)| text.unwrap_or_else(|| item.clone()));
            (!is_known).then(|| Value::List(items.collect()))
        }
        // an enum, whose type the native driver does not know: the catalog quotes
        // the names of enums, and only those
        (Value::String(text), db::Type::Custom(name)) if name.starts_with('"') => Some(Value::String(text.clone())),
        (value, ty) => {
            let is_time = matches!(ty, db::Type::Timestamp(_) | db::Type::DateTime(_));
            text::sent(value, is_time).map(Value::String)
        }
    }
}

/// The cast of a parameter with the text of a `ty`, and its own type.
pub(super) fn cast_from_text(ty: &db::Type) -> Result<(String, db::Type)> {
    let (item, list) = match ty {
        db::Type::List(item) => (item.as_ref(), "[]"),
        ty => (ty, ""),
    };

    let Some(name) = type_name(item) else { return unsupported(format!("a value of type {ty:?}")) };
    let cast = if name == "text" { String::new() } else { format!("::text{list}::{name}{list}") };
    let text = if list.is_empty() { db::Type::Text } else { db::Type::List(Box::new(db::Type::Text)) };
    Ok((cast, text))
}

pub(super) fn is_json(ty: &db::Type) -> bool {
    matches!(ty, db::Type::Custom(name) if name == "json")
}

pub(super) fn infer(value: &Value) -> db::Type {
    match value {
        Value::Bool(_) => db::Type::Boolean,
        Value::I8(_) | Value::I16(_) => db::Type::Integer(2),
        Value::I32(_) => db::Type::Integer(4),
        Value::I64(_) => db::Type::Integer(8),
        Value::U8(_) | Value::U16(_) => db::Type::Integer(4),
        Value::U32(_) | Value::U64(_) => db::Type::Integer(8),
        Value::F32(_) => db::Type::Float(4),
        Value::F64(_) => db::Type::Float(8),
        Value::List(items) => db::Type::List(Box::new(items.first().map(infer).unwrap_or(db::Type::Text))),
        _ => db::Type::Text,
    }
}
