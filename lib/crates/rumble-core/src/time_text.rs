//! Dates and times as clients write them.

use async_graphql::Value as Gql;
use jiff::civil::DateTime;
use jiff::fmt::temporal::Pieces;
use jiff::{Timestamp, ToSpan};

/// The last year of a `timestamp` in Postgres.
const LAST_TIME: i64 = 294_276;

/// The last year of a `date`.
const LAST_DATE: i64 = 5_874_897;

/// The first year both have, 4713 BC.
const FIRST: i64 = -4712;

/// A point in time as ISO 8601 text, with an offset or without. Answers are
/// checked, too, the items of a list one by one, so nulls have to pass and what
/// only a database can hold.
pub(crate) fn is_time(value: &Gql) -> bool {
    is_until(value, LAST_TIME)
}

/// A date as ISO 8601 text; one with a time counts as its day.
pub(crate) fn is_date(value: &Gql) -> bool {
    is_until(value, LAST_DATE)
}

fn is_until(value: &Gql, last: i64) -> bool {
    match value {
        Gql::Null => true,
        Gql::String(s) => matches!(s.as_str(), "infinity" | "-infinity") || is_calendar_date(s, last),
        _ => false,
    }
}

/// Whether `text` starts with a date that exists, whatever its year.
fn is_calendar_date(text: &str, last: i64) -> bool {
    let Some((year, rest)) = split_year(text) else { return false };
    // no parser knows every year, but all know one with the same days
    let alike = 2000 + year.rem_euclid(400);
    // Postgres can't read a zone in brackets
    let names_zone = rest.contains('[') && in_utc(text).is_none();
    (FIRST..=last).contains(&year) && !names_zone && Pieces::parse(&format!("{alike}{rest}")).is_ok()
}

/// The year `text` starts with and what follows it: `2024-…`, `12024-…` or
/// `0044-… BC` as Postgres writes them, `+012024-…` or `-000043-…` as
/// JavaScript does. The year before 1 is 0.
fn split_year(text: &str) -> Option<(i64, &str)> {
    let (text, is_bc) = text.strip_suffix(" BC").map_or((text, false), |text| (text, true));
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let (year, rest) = digits.split_at(end);
    // `20240301` has none of its own
    if end < 4 || !rest.starts_with('-') {
        return None;
    }

    let year: i64 = year.parse().ok()?;
    Some((
        if is_bc {
            1 - year
        } else if text.starts_with('-') {
            -year
        } else {
            year
        },
        rest,
    ))
}

/// `text` in UTC, `None` when it names no offset. Postgres ignores the offset
/// of what it writes to a `timestamp`.
pub(crate) fn in_utc(text: &str) -> Option<String> {
    text.parse::<Timestamp>().ok().map(|at| at.to_string())
}

/// The millisecond that `text` names, as its start and that of the next one.
/// `None` for a time with microseconds, and for one that only Postgres knows:
/// `infinity`, or a year after 9999.
pub(crate) fn millisecond_of(text: &str) -> Option<(String, String)> {
    let (micros, end) = match text.parse::<Timestamp>() {
        Ok(at) => (at.subsec_microsecond(), at.checked_add(1.millisecond()).ok()?.to_string()),
        // without an offset, and so is its end
        Err(_) => {
            let at = text.parse::<DateTime>().ok()?;
            (at.microsecond().into(), at.checked_add(1.millisecond()).ok()?.to_string())
        }
    };

    (micros % 1000 == 0).then(|| (text.to_owned(), end))
}

/// `text` with its year as Postgres reads it, which knows no signs.
pub(crate) fn for_postgres(text: String) -> String {
    match split_year(&text) {
        Some((year, rest)) if year < 1 => format!("{:04}{rest} BC", 1 - year),
        Some((year, rest)) if text.starts_with('+') => format!("{year:04}{rest}"),
        _ => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_become_utc() {
        assert_eq!(in_utc("2024-03-01T12:30:00.5+02:00").as_deref(), Some("2024-03-01T10:30:00.5Z"));
        assert_eq!(in_utc("2024-03-01T12:30:00Z").as_deref(), Some("2024-03-01T12:30:00Z"));
        assert_eq!(in_utc("2024-03-01T12:30:00"), None);
        assert_eq!(in_utc("2024-03-01"), None);
    }

    #[test]
    fn milliseconds_end_where_the_next_starts() {
        for (text, end) in [
            ("2024-03-01T12:30:00.123Z", "2024-03-01T12:30:00.124Z"),
            ("2024-12-31T23:59:59.999Z", "2025-01-01T00:00:00Z"),
            ("2024-03-01T12:30:00+02:00", "2024-03-01T10:30:00.001Z"),
            ("2024-03-01T12:30:00.5", "2024-03-01T12:30:00.501"),
            ("2024-03-01", "2024-03-01T00:00:00.001"),
            ("1969-12-31T23:59:59.999Z", "1970-01-01T00:00:00Z"),
        ] {
            assert_eq!(millisecond_of(text), Some((text.into(), end.into())));
        }

        for text in
            ["2024-03-01T12:30:00.123456Z", "2024-03-01T12:30:00.123456", "1969-01-01T00:00:00.000001Z", "infinity"]
        {
            assert_eq!(millisecond_of(text), None, "{text}");
        }
    }

    #[test]
    fn years_are_written_for_postgres() {
        for (text, expected) in [
            ("+012024-03-01T00:00:00Z", "12024-03-01T00:00:00Z"),
            ("-000043-03-15", "0044-03-15 BC"),
            ("0000-02-29", "0001-02-29 BC"),
            ("0044-03-15 BC", "0044-03-15 BC"),
            ("2024-03-01", "2024-03-01"),
            ("infinity", "infinity"),
        ] {
            assert_eq!(for_postgres(text.into()), expected);
        }
    }

    #[test]
    fn dates_reach_further_than_times() {
        for (text, date, time) in [
            ("294276-12-31", true, true),
            ("294277-01-01", true, false),
            ("5874898-01-01", false, false),
            ("4713-12-31 BC", true, true),
            ("4714-12-31 BC", false, false),
        ] {
            assert_eq!((is_date(&Gql::from(text)), is_time(&Gql::from(text))), (date, time), "{text}");
        }
    }

    #[test]
    fn only_text_of_a_time_is_one() {
        for text in [
            "2024-03-01T12:30:00.500Z",
            "2024-03-01T12:30:00+02:00",
            "2024-03-01 12:30:00",
            "2024-03-01",
            "infinity",
            "+010000-01-01T00:00:00Z",
            "10000-01-01 00:00:00",
            "0044-03-15 12:00:00 BC",
            "2024-03-01T12:30:00+01:00[Europe/Berlin]",
        ] {
            assert!(is_time(&Gql::from(text)), "{text}");
        }

        // of a nullable column
        assert!(is_time(&Gql::Null));

        for text in [
            "soon",
            "2024-02-30",
            "foo BC",
            "12345",
            "99999-foo",
            "10001-02-29",
            "0002-02-29 BC",
            "2024-03-01T12:30:00[Europe/Berlin]",
            "",
        ] {
            assert!(!is_time(&Gql::from(text)), "{text}");
        }

        for value in [Gql::from(5), Gql::Boolean(true), Gql::List(vec![])] {
            assert!(!is_time(&value), "{value}");
        }
    }
}
