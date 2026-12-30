//! Decimal numbers as text, which keeps every digit they have. JSON numbers
//! are rounded to the 64 bits most clients have for them.

use serde_json::{Number, Value as Json};

use crate::engine::Error;

/// How many digits a `numeric` of Postgres has room for before the point, and
/// after it.
const MOST_DIGITS: (usize, usize) = (131_072, 16_383);

/// The largest exponent that is written out. It covers those of JSON numbers;
/// a few more characters would ask for text of any length.
const MOST_EXPONENT: i32 = 400;

/// A client's decimal number, which may come as a number, too.
pub(crate) fn read(json: &Json) -> Result<String, Error> {
    let text = match json {
        Json::String(text) => plain(text),
        Json::Number(n) => plain_digits(n),
        _ => None,
    };

    text.ok_or_else(|| Error::bad_request(format!("{json} is not a decimal number")))
}

/// Whether a `numeric` of Postgres is a number: it also holds `NaN` and
/// `Infinity`.
pub(super) fn is_number(text: &str) -> bool {
    text.ends_with(|c: char| c.is_ascii_digit())
}

/// The number `text` is, without an exponent: `1e-7` is `0.0000001`. `None` for
/// text that is something else, or no number for Postgres.
pub(super) fn plain(text: &str) -> Option<String> {
    let plain = match text.split_once(['e', 'E']) {
        None => text.to_owned(),
        Some((number, exponent)) => shifted(number, exponent.parse().ok()?)?,
    };

    let (whole, fraction) = digits(&plain)?;
    (whole.len() <= MOST_DIGITS.0 && fraction.len() <= MOST_DIGITS.1).then_some(plain)
}

/// `number` with its point moved by `by` digits to the right.
fn shifted(number: &str, by: i32) -> Option<String> {
    let sign = if number.starts_with('-') { "-" } else { "" };
    let (whole, fraction) = digits(number).filter(|_| by.abs() <= MOST_EXPONENT)?;
    let missing = usize::try_from(by.abs()).ok()?;
    let zeros = "0".repeat(missing);
    let all = if by < 0 { format!("{zeros}{whole}{fraction}") } else { format!("{whole}{fraction}{zeros}") };
    let point = if by < 0 { whole.len() } else { whole.len() + missing };
    let (whole, fraction) = all.split_at(point);

    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    // the zeros that were only there to be moved over
    let fraction = if by < 0 { fraction } else { fraction.trim_end_matches('0') };
    Some(if fraction.is_empty() { format!("{sign}{whole}") } else { format!("{sign}{whole}.{fraction}") })
}

/// A number without an exponent.
fn plain_digits(n: &Number) -> Option<String> {
    match n.as_i128() {
        Some(n) => Some(n.to_string()),
        None => n.as_f64().map(|n| n.to_string()),
    }
}

/// How many digits a decimal number without an exponent has.
pub(super) fn count_digits(text: &str) -> Option<usize> {
    digits(text).map(|(whole, fraction)| whole.trim_start_matches('0').len() + fraction.len())
}

/// The digits before and after the point, `None` for text that is no number or
/// has an exponent.
fn digits(text: &str) -> Option<(&str, &str)> {
    let number = text.strip_prefix('-').unwrap_or(text);
    let is_digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    match number.split_once('.') {
        Some((whole, fraction)) => (is_digits(whole) && is_digits(fraction)).then_some((whole, fraction)),
        None => is_digits(number).then_some((number, "")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn decimals_keep_their_digits() {
        for (json, text) in [
            (json!("12345678901234567.89"), "12345678901234567.89"),
            (json!("1.50"), "1.50"),
            (json!("-0"), "-0"),
            (json!(1.5), "1.5"),
            (json!(-3), "-3"),
            (json!(1e21), "1000000000000000000000"),
            (json!(1e-7), "0.0000001"),
            (json!("1e-7"), "0.0000001"),
            (json!("-1.25E+1"), "-12.5"),
            (json!("1.5e3"), "1500"),
            (json!("0e5"), "0"),
            (json!("120e-1"), "12.0"),
        ] {
            assert_eq!(read(&json).unwrap(), text, "{json}");
        }
    }

    #[test]
    fn what_is_no_decimal_is_refused() {
        let too_long = "1".repeat(MOST_DIGITS.0 + 1);
        for text in
            ["", "-", "1.", ".5", "NaN", "Infinity", "1.2.3", "+1", "1,5", "0x1", " 1", "1e", "e1", "1e401", &too_long]
        {
            assert!(read(&json!(text)).is_err(), "{text}");
        }

        for json in [json!(true), json!([1]), json!({})] {
            assert!(read(&json).is_err(), "{json}");
        }
    }

    #[test]
    fn digits_are_counted_without_leading_zeros() {
        assert_eq!(count_digits("-0012.50"), Some(4));
        assert_eq!(count_digits("0.1"), Some(1));
        assert_eq!(count_digits("1e5"), None);
    }

    #[test]
    fn postgres_has_numerics_that_are_no_numbers() {
        assert!(is_number("1.50"));
        assert!(!["NaN", "Infinity", "-Infinity"].into_iter().any(is_number));
    }
}
