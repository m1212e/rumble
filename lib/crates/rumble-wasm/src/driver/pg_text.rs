//! Postgres' text format, in which node-postgres hands over every value.

use std::borrow::Cow;

use toasty_core::stmt::{Type, Value};

/// The number Postgres gives a column's type; 0 when the client told none.
pub(super) type Oid = u32;

pub(super) fn bad(what: &'static str) -> toasty_core::Error {
    toasty_core::Error::type_conversion(Value::Null, what)
}

/// A value in Postgres' text format.
pub(super) fn read(text: String, ty: Option<&Type>, oid: Oid) -> toasty_core::Result<Value> {
    fn number<T: std::str::FromStr>(text: &str, what: &'static str) -> toasty_core::Result<T> {
        text.parse().map_err(|_| bad(what))
    }

    Ok(match ty {
        Some(Type::I8) => Value::I8(number(&text, "integer")?),
        Some(Type::I16) => Value::I16(number(&text, "integer")?),
        Some(Type::I32) => Value::I32(number(&text, "integer")?),
        Some(Type::I64) => Value::I64(number(&text, "integer")?),
        Some(Type::U8) => Value::U8(number(&text, "integer")?),
        Some(Type::U16) => Value::U16(number(&text, "integer")?),
        Some(Type::U32) => Value::U32(number(&text, "integer")?),
        Some(Type::U64) => Value::U64(number(&text, "integer")?),
        Some(Type::F32) => Value::F32(number(&text, "f32")?),
        Some(Type::F64) => Value::F64(number(&text, "f64")?),
        Some(Type::Bool) => Value::Bool(match text.as_str() {
            "t" | "true" => true,
            "f" | "false" => false,
            _ => return Err(bad("bool")),
        }),
        // text, and columns the engine reads as text (dates, JSON, numeric...)
        Some(Type::String | Type::Uuid) => Value::String(plain(text, oid)),
        Some(Type::List(item)) => {
            let item_oid = item_of(oid);
            let items = parse_array(&text).into_iter().map(|v| match v {
                Some(v) => read(v, Some(item), item_oid),
                None => Ok(Value::Null),
            });

            Value::List(items.collect::<Result<_, _>>()?)
        }
        Some(other) => {
            return Err(toasty_core::Error::unsupported_feature(format!("{other:?} in the JS driver")));
        }
        None => match oid {
            BOOL => read(text, Some(&Type::Bool), oid)?,
            INT2 | INT4 | OID | FLOAT4 | FLOAT8 => read(text, Some(&Type::F64), oid)?,
            _ => Value::String(plain(text, oid)),
        },
    })
}

const BOOL: Oid = 16;
const BYTEA: Oid = 17;
const INT2: Oid = 21;
const INT4: Oid = 23;
const OID: Oid = 26;
const POINT: Oid = 600;
const FLOAT4: Oid = 700;
const FLOAT8: Oid = 701;
const CIRCLE: Oid = 718;
const TIMESTAMP: Oid = 1114;
const TIMESTAMPTZ: Oid = 1184;

/// The item type of an array type, for those [`plain`] rewrites.
fn item_of(array: Oid) -> Oid {
    match array {
        1000 => BOOL,
        1001 => BYTEA,
        1017 => POINT,
        719 => CIRCLE,
        1115 => TIMESTAMP,
        1185 => TIMESTAMPTZ,
        _ => 0,
    }
}

/// The text the engine passes on for a value: Postgres' own, but timestamps in
/// ISO 8601 and geometry as JSON.
fn plain(text: String, oid: Oid) -> String {
    let rewritten = match oid {
        TIMESTAMP | TIMESTAMPTZ => iso_timestamp(&text),
        BOOL => match text.as_str() {
            "t" => Some("true".into()),
            "f" => Some("false".into()),
            _ => None,
        },
        // (x,y)
        POINT => numbers(&text).map(|n| format!(r#"{{"x":{},"y":{}}}"#, n[0], n[1])),
        // <(x,y),r>
        CIRCLE => numbers(&text).map(|n| format!(r#"{{"x":{},"y":{},"radius":{}}}"#, n[0], n[1], n[2])),
        BYTEA => text.strip_prefix("\\x").map(|hex| {
            let pairs = (0..hex.len() / 2).filter_map(|i| hex.get(i * 2..i * 2 + 2));
            let bytes: Vec<u8> = pairs.filter_map(|pair| u8::from_str_radix(pair, 16).ok()).collect();
            buffer_json(&bytes)
        }),
        _ => None,
    };

    rewritten.unwrap_or(text)
}

/// Bytes as `JSON.stringify` writes a `Buffer`.
pub(super) fn buffer_json(bytes: &[u8]) -> String {
    let bytes: Vec<String> = bytes.iter().map(u8::to_string).collect();
    format!(r#"{{"type":"Buffer","data":[{}]}}"#, bytes.join(","))
}

/// The numbers of a point or circle as JSON, which has no `NaN` and `Infinity`.
fn numbers(text: &str) -> Option<Vec<&str>> {
    let json = |n| if str::parse::<f64>(n).is_ok_and(f64::is_finite) { n } else { "null" };
    let numbers: Vec<_> = text.split(',').map(|n| json(n.trim_matches(['(', ')', '<', '>']))).collect();
    (numbers.len() >= 2).then_some(numbers)
}

/// `2024-03-01 12:30:00.5+02` as `2024-03-01T10:30:00.500Z`; without an offset
/// it is UTC. Microseconds stay when there are some. Years outside 1 to 9999
/// get a sign and six digits, with year 0 before year 1. Nothing for
/// `infinity`.
fn iso_timestamp(text: &str) -> Option<String> {
    let (text, bc) = match text.strip_suffix(" BC") {
        Some(text) => (text, true),
        None => (text, false),
    };

    let (date, rest) = text.split_once(' ')?;
    let (time, offset) = match rest.find(['+', '-']) {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };

    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    // microseconds only when there are some
    let micros = format!("{:0<6.6}", fraction);
    let fraction = micros.strip_suffix("000").unwrap_or(&micros);
    if !bc && date.len() == 10 && matches!(offset, "" | "+00") {
        return Some(format!("{date}T{clock}.{fraction}Z"));
    }

    let mut parts = date.split('-').map(|p| p.parse::<i64>().ok());
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    let year = if bc { 1 - year } else { year };
    let offset = seconds(offset.get(1..).unwrap_or(""))? * if offset.starts_with('-') { -1 } else { 1 };
    let total = days_from_civil(year, month, day) * 86_400 + seconds(clock)? - offset;

    let (year, month, day) = civil_from_days(total.div_euclid(86_400));
    let second = total.rem_euclid(86_400);
    let year = if (1..=9999).contains(&year) { format!("{year:04}") } else { format!("{year:+07}") };
    let (h, m, s) = (second / 3600, second / 60 % 60, second % 60);
    Some(format!("{year}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{fraction}Z"))
}

/// The engine's `2024-03-01T12:30:00.500Z` as Postgres' `2024-03-01
/// 12:30:00.5`, with `+00` for a time zone; `infinity` as it is.
pub(crate) fn postgres_time(iso: &str, zone: bool) -> String {
    let Some((date, time)) = iso.strip_suffix('Z').and_then(|text| text.split_once('T')) else {
        return iso.into();
    };

    let time = time.trim_end_matches('0');
    // the zeros of `10:00:00.000` before the dot belong to the time
    let time = if time.ends_with('.') { &iso[date.len() + 1..][..time.len() - 1] } else { time };
    let zone = if zone { "+00" } else { "" };

    // years outside 1 to 9999 have a sign and six digits, year 0 is 1 BC
    let (year, day) = date.split_at(date.len() - "-MM-DD".len());
    match year.parse::<i64>() {
        Ok(year) if year < 1 => format!("{:04}{day} {time}{zone} BC", 1 - year),
        Ok(year) => format!("{year:04}{day} {time}{zone}"),
        Err(_) => iso.into(),
    }
}

/// Postgres' `10000-01-01` and `0044-03-15 BC` in ISO 8601, which gives years
/// outside 1 to 9999 a sign and six digits, with year 0 before year 1.
pub(crate) fn iso_day(text: &str) -> Cow<'_, str> {
    let (date, bc) = match text.strip_suffix(" BC") {
        Some(date) => (date, true),
        None => (text, false),
    };

    let Some((year, day)) = date.split_once('-') else { return text.into() };
    match year.parse::<i64>() {
        Ok(year) if bc => format!("{:+07}-{day}", 1 - year).into(),
        Ok(year) if year > 9999 => format!("{year:+07}-{day}").into(),
        _ => text.into(),
    }
}

/// The seconds of `hh`, `hh:mm` or `hh:mm:ss`.
fn seconds(clock: &str) -> Option<i64> {
    let parts = clock.split(':').filter(|p| !p.is_empty()).zip([3600, 60, 1]);
    parts.map(|(part, unit)| Some(part.parse::<i64>().ok()? * unit)).sum()
}

/// Days since 1970-01-01 in the Gregorian calendar, counting years from March
/// so that the leap day comes last.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let (era, of_era) = (year.div_euclid(400), year.rem_euclid(400));
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

/// The inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let (era, of_era) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    let year = year + era * 400 + i64::from(month <= 2);
    (year, month, of_year - (153 * shifted + 2) / 5 + 1)
}

/// A one-dimensional Postgres array literal, e.g. `{a,"b c",NULL}`.
fn parse_array(text: &str) -> Vec<Option<String>> {
    // `[0:1]={...}` when the first index is not 1
    let text = if text.starts_with('[') { text.split_once('=').map_or(text, |(_, items)| items) } else { text };
    let inner = text.trim().trim_start_matches('{').trim_end_matches('}');
    let mut out = Vec::new();
    if inner.is_empty() {
        return out;
    }

    let mut chars = inner.chars().peekable();
    loop {
        let mut item = String::new();
        let quoted = chars.peek() == Some(&'"');
        if quoted {
            chars.next();

            while let Some(c) = chars.next() {
                match c {
                    '\\' => item.extend(chars.next()),
                    '"' => break,
                    c => item.push(c),
                }
            }
        }

        while let Some(&c) = chars.peek() {
            if c == ',' {
                break;
            }

            item.push(c);
            chars.next();
        }

        out.push(if !quoted && item == "NULL" { None } else { Some(item) });

        if chars.next().is_none() {
            break;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_become_iso_in_utc() {
        for (postgres, iso) in [
            ("2024-03-01 12:30:00", "2024-03-01T12:30:00.000Z"),
            ("2024-03-01 12:30:00.5", "2024-03-01T12:30:00.500Z"),
            ("2024-03-01 12:30:00.123987+00", "2024-03-01T12:30:00.123987Z"),
            ("2024-03-01 00:30:00+02", "2024-02-29T22:30:00.000Z"),
            ("2023-12-31 23:30:00-05:30", "2024-01-01T05:00:00.000Z"),
            ("1890-01-01 00:00:00+00:53:28", "1889-12-31T23:06:32.000Z"),
            ("0044-03-15 12:00:00+00 BC", "-000043-03-15T12:00:00.000Z"),
            ("0001-12-31 23:00:00-02 BC", "0001-01-01T01:00:00.000Z"),
            ("10000-01-01 00:00:00", "+010000-01-01T00:00:00.000Z"),
        ] {
            assert_eq!(iso_timestamp(postgres).as_deref(), Some(iso), "{postgres}");
        }

        assert_eq!(plain("infinity".into(), TIMESTAMPTZ), "infinity");
        assert_eq!(plain("-infinity".into(), TIMESTAMP), "-infinity");
    }

    #[test]
    fn days_become_iso() {
        for (postgres, iso) in [
            ("2024-03-01", "2024-03-01"),
            ("9999-12-31", "9999-12-31"),
            ("10000-01-01", "+010000-01-01"),
            ("0001-12-31 BC", "+000000-12-31"),
            ("0044-03-15 BC", "-000043-03-15"),
            ("infinity", "infinity"),
            ("-infinity", "-infinity"),
        ] {
            assert_eq!(iso_day(postgres), iso, "{postgres}");
        }
    }

    #[test]
    fn days_and_dates_convert_both_ways() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        for days in (-1_000_000..4_000_000).step_by(97) {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
    }

    #[test]
    fn other_types_keep_the_form_node_postgres_gave_them() {
        assert_eq!(plain("(1.5,-2)".into(), POINT), r#"{"x":1.5,"y":-2}"#);
        assert_eq!(plain("(NaN,Infinity)".into(), POINT), r#"{"x":null,"y":null}"#);
        assert_eq!(plain("<(1,2),3>".into(), CIRCLE), r#"{"x":1,"y":2,"radius":3}"#);
        assert_eq!(plain("\\x01ff".into(), BYTEA), r#"{"type":"Buffer","data":[1,255]}"#);
        assert_eq!(plain("2024-03-01".into(), 1082), "2024-03-01");
    }

    #[test]
    fn arrays_are_read_item_by_item() {
        let list = |text: &str, ty, oid| match read(text.into(), Some(&Type::List(Box::new(ty))), oid).unwrap() {
            Value::List(items) => items,
            other => panic!("{other:?}"),
        };

        assert_eq!(list("{1,NULL,3}", Type::I32, 1007), [Value::I32(1), Value::Null, Value::I32(3)]);
        assert_eq!(list("[0:1]={1,2}", Type::I32, 1007), [Value::I32(1), Value::I32(2)]);
        assert_eq!(list("{t,f}", Type::Bool, 1000), [Value::Bool(true), Value::Bool(false)]);
        assert!(list("{}", Type::String, 1009).is_empty());

        assert_eq!(
            list(r#"{"2024-03-01 12:30:00+02"}"#, Type::String, 1185),
            [Value::String("2024-03-01T10:30:00.000Z".into())]
        );

        assert_eq!(
            list(r#"{"{\"a\": \"b,c\"}","NULL"}"#, Type::String, 3807),
            [Value::String(r#"{"a": "b,c"}"#.into()), Value::String("NULL".into())]
        );
    }

    #[test]
    fn timestamps_read_as_postgres_writes_them() {
        for (iso, postgres) in [
            ("2024-03-01T12:30:00.000Z", "2024-03-01 12:30:00"),
            ("2024-03-01T12:30:00.500Z", "2024-03-01 12:30:00.5"),
            ("2024-03-01T12:30:10.123450Z", "2024-03-01 12:30:10.12345"),
            ("-000043-03-15T12:00:00.000Z", "0044-03-15 12:00:00 BC"),
            ("+010000-01-01T00:00:00.000Z", "10000-01-01 00:00:00"),
            ("infinity", "infinity"),
        ] {
            assert_eq!(postgres_time(iso, false), postgres, "{iso}");
        }

        assert_eq!(postgres_time("2024-03-01T12:30:00.500Z", true), "2024-03-01 12:30:00.5+00");
    }
}
