//! Values of the types JSON has no form of its own for, as text: uuids, bytes,
//! and what Toasty has behind its features (jiff, rust_decimal, bigdecimal,
//! net).

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde_json::Value as Json;
use toasty_core::stmt::{Type, Uuid, Value};

use crate::Error;

/// How many digits a `Decimal` always has room for.
const DECIMAL_DIGITS: usize = 28;

/// The types of these values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextType {
    Uuid,
    Bytes,
    Timestamp,
    Zoned,
    DateTime,
    Date,
    Time,
    Decimal,
    BigDecimal,
    Cidr,
    Inet,
    MacAddr,
    MacAddr8,
}

impl TextType {
    /// `None` for types that go through JSON as they are.
    pub(crate) fn of(ty: &Type) -> Option<Self> {
        let name = match ty {
            // could be long
            Type::List(_) | Type::Record(_) | Type::Union(_) => return None,
            // Toasty's features may be on without rumble knowing, and most of
            // these types only exist with one: they go by their names
            ty => format!("{ty:?}"),
        };

        Some(match name.as_str() {
            "Uuid" => Self::Uuid,
            "Bytes" => Self::Bytes,
            "Timestamp" => Self::Timestamp,
            "Zoned" => Self::Zoned,
            "DateTime" => Self::DateTime,
            "Date" => Self::Date,
            "Time" => Self::Time,
            "Decimal" => Self::Decimal,
            "BigDecimal" => Self::BigDecimal,
            "Cidr" => Self::Cidr,
            "Inet" => Self::Inet,
            "MacAddr" => Self::MacAddr,
            "MacAddr8" => Self::MacAddr8,
            _ => return None,
        })
    }

    fn is_decimal(self) -> bool {
        matches!(self, Self::Decimal | Self::BigDecimal)
    }

    /// A value of it, in a message.
    fn described(self) -> &'static str {
        match self {
            Self::Uuid => "a uuid",
            Self::Bytes => "base64 text",
            Self::Decimal | Self::BigDecimal => "a decimal number that fits",
            Self::Timestamp | Self::Zoned | Self::DateTime => "a point in time",
            Self::Date => "a date",
            Self::Time => "a time",
            Self::Cidr | Self::Inet | Self::MacAddr | Self::MacAddr8 => "a network address",
        }
    }
}

/// The text of a value JSON has no form for, `None` for any other. Reading it as
/// the same type gives the same value.
pub(crate) fn text(value: &Value) -> Option<String> {
    match value {
        Value::Bytes(bytes) => Some(BASE64_STANDARD.encode(bytes)),
        value if matches!(TextType::of(&value.infer_ty()), Some(TextType::Cidr | TextType::Inet)) => exact(value),
        value => exact(value).map(|text| without_empty_digits(&text)),
    }
}

/// The text Toasty itself stores a value as that JSON has no form for.
fn exact(value: &Value) -> Option<String> {
    match value {
        Value::Uuid(uuid) => Some(uuid.to_string()),
        Value::Null
        | Value::Bool(_)
        | Value::I8(_)
        | Value::I16(_)
        | Value::I32(_)
        | Value::I64(_)
        | Value::U8(_)
        | Value::U16(_)
        | Value::U32(_)
        | Value::U64(_)
        | Value::F32(_)
        | Value::F64(_)
        | Value::String(_)
        | Value::Bytes(_)
        | Value::List(_)
        | Value::Record(_)
        | Value::Object(_)
        | Value::SparseRecord(_) => None,
        // there are more with the features of Toasty
        #[allow(unreachable_patterns)]
        value => match Type::String.cast(&(), value.clone()) {
            Ok(Value::String(text)) => Some(text),
            _ => None,
        },
    }
}

/// Toasty writes times with nine digits after the seconds, needed or not.
fn without_empty_digits(text: &str) -> String {
    let Some((seconds, rest)) = text.split_once('.').filter(|(seconds, _)| seconds.contains(':')) else {
        return text.to_owned();
    };

    let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    let (digits, zone) = rest.split_at(digits);
    match digits.trim_end_matches('0') {
        "" => format!("{seconds}{zone}"),
        digits => format!("{seconds}.{digits}{zone}"),
    }
}

/// A value of the type `ty`, which is a `text_type`, from its text, or a
/// decimal from a number.
pub(super) fn parse(ty: &Type, text_type: TextType, json: &Json) -> Result<Value, Error> {
    let bad = || Error::bad_request(format!("{json} is not {}", text_type.described()));
    let text = match json {
        Json::String(text) => text.clone(),
        Json::Number(n) if text_type.is_decimal() => plain_digits(n).ok_or_else(bad)?,
        _ => return Err(bad()),
    };

    // Toasty panics for a uuid or a decimal it can't read
    let text = match text_type {
        TextType::Uuid => return text.parse::<Uuid>().map(Value::Uuid).map_err(|_| bad()),
        TextType::Bytes => return BASE64_STANDARD.decode(&text).map(Value::Bytes).map_err(|_| bad()),
        TextType::Decimal => Some(text).filter(|text| digits_of(text).is_some_and(|digits| digits <= DECIMAL_DIGITS)),
        TextType::BigDecimal => Some(text).filter(|text| digits_of(text).is_some()),
        TextType::Timestamp => instant(&text).map(|at| at.to_string()),
        TextType::Zoned if text.contains('[') => Some(text),
        TextType::Zoned => instant(&text).map(|at| format!("{at}[UTC]")),
        TextType::DateTime => instant(&text).map(|at| TimeZone::UTC.to_datetime(at).to_string()),
        _ => Some(text),
    };

    ty.cast(&(), Value::String(text.ok_or_else(bad)?)).map_err(|_| bad())
}

/// A number without an exponent.
fn plain_digits(n: &serde_json::Number) -> Option<String> {
    match n.as_i128() {
        Some(n) => Some(n.to_string()),
        None => n.as_f64().map(|n| n.to_string()),
    }
}

/// How many digits a decimal number without an exponent has, `None` for text
/// that is something else.
fn digits_of(text: &str) -> Option<usize> {
    let number = text.strip_prefix('-').unwrap_or(text);
    let (whole, fraction) = number.split_once('.').unwrap_or((number, "0"));
    let is_digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let count = whole.trim_start_matches('0').len() + number.split_once('.').map_or(0, |(_, f)| f.len());
    (is_digits(whole) && is_digits(fraction)).then_some(count)
}

/// The point in time `text` names; in UTC when it doesn't say where.
pub(super) fn instant(text: &str) -> Option<Timestamp> {
    let in_utc = |at: DateTime| TimeZone::UTC.to_timestamp(at).ok();
    text.parse().ok().or_else(|| text.parse::<DateTime>().ok().and_then(in_utc))
}

/// Bytes as the text Postgres reads and writes: `\x00ff`.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::from("\\x"), |hex, byte| format!("{hex}{byte:02x}"))
}

/// What a statement sends for a value JSON has no form for: text that Postgres
/// reads as `ty`. `None` for a value every driver knows.
pub(crate) fn sent(value: &Value, is_time: bool) -> Option<String> {
    match value {
        Value::Bytes(bytes) => Some(hex(bytes)),
        value => {
            let text = exact(value)?;
            // Postgres doesn't know the zone Toasty writes after the offset
            let at = if is_time { instant(&text) } else { None };
            Some(at.map_or(text, |at| at.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn uuids_and_bytes_are_text_both_ways() {
        let text = "01900000-0000-7000-8000-000000000001";
        let uuid = parse(&Type::Uuid, TextType::Uuid, &json!(text)).unwrap();
        assert_eq!(super::text(&uuid).as_deref(), Some(text));
        assert!(parse(&Type::Uuid, TextType::Uuid, &json!("no uuid")).is_err());
        assert!(parse(&Type::Uuid, TextType::Uuid, &json!(1)).is_err());

        let bytes = parse(&Type::Bytes, TextType::Bytes, &json!("AP8=")).unwrap();
        assert_eq!(bytes, Value::Bytes(vec![0, 255]));
        assert_eq!(super::text(&bytes).as_deref(), Some("AP8="));
        assert_eq!(sent(&bytes, false).as_deref(), Some("\\x00ff"));
        assert!(parse(&Type::Bytes, TextType::Bytes, &json!("%")).is_err());
    }

    #[test]
    fn only_plain_digits_are_a_decimal() {
        assert_eq!(digits_of("-0012.50"), Some(4));
        assert_eq!(digits_of("0.1"), Some(1));
        for text in ["", "-", "1e5", "1.", ".5", "NaN", "1.2.3", "+1"] {
            assert_eq!(digits_of(text), None, "{text}");
        }

        assert_eq!(plain_digits(json!(1e21).as_number().unwrap()).as_deref(), Some("1000000000000000000000"));
    }

    #[test]
    fn empty_digits_of_times_go() {
        assert_eq!(without_empty_digits("15:22:45.000000000"), "15:22:45");
        assert_eq!(without_empty_digits("2024-06-19T15:22:45.120000000-04:00[X]"), "2024-06-19T15:22:45.12-04:00[X]");
        assert_eq!(without_empty_digits("1.500000000"), "1.500000000");
    }

    #[test]
    fn a_time_without_an_offset_is_in_utc() {
        let at = instant("2024-03-01T12:30:00Z");
        assert!(at.is_some());
        for text in ["2024-03-01T12:30:00", "2024-03-01T14:30:00+02:00", "2024-03-01T07:30:00-05:00[America/New_York]"]
        {
            assert_eq!(instant(text), at, "{text}");
        }

        assert!(instant("2024-03-01").is_some());
        assert_eq!(instant("soon"), None);
    }
}
