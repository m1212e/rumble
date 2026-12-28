//! Dates and times as clients write them.

use async_graphql::Value as Gql;
use jiff::Timestamp;
use jiff::fmt::temporal::Pieces;

/// A date as ISO 8601 text, or a point in time with an offset or without. Answers are
/// checked, too, the items of a list one by one, so nulls have to pass and what
/// only a database can hold.
pub(crate) fn is_time(value: &Gql) -> bool {
    match value {
        Gql::Null => true,
        Gql::String(s) => Pieces::parse(s).is_ok() || is_beyond(s),
        _ => false,
    }
}

/// What Postgres and JavaScript have next to the usual years: infinity, and
/// years of more than four digits or before our era.
fn is_beyond(text: &str) -> bool {
    let year = |s: &str| s.split('-').next().is_some_and(|y| y.len() > 4 && y.bytes().all(|b| b.is_ascii_digit()));
    matches!(text, "infinity" | "-infinity") || text.ends_with(" BC") || year(text.trim_start_matches(['+', '-']))
}

/// `text` in UTC, `None` when it names no offset. Postgres ignores the offset
/// of what it writes to a `timestamp`.
pub(crate) fn in_utc(text: &str) -> Option<String> {
    text.parse::<Timestamp>().ok().map(|at| at.to_string())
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
    fn only_text_of_a_time_is_one() {
        for text in [
            "2024-03-01T12:30:00.500Z",
            "2024-03-01T12:30:00+02:00",
            "2024-03-01 12:30:00",
            "2024-03-01",
            "infinity",
            "+010000-01-01T00:00:00Z",
        ] {
            assert!(is_time(&Gql::from(text)), "{text}");
        }

        // of a nullable column
        assert!(is_time(&Gql::Null));

        for value in [Gql::from("soon"), Gql::from("2024-02-30"), Gql::from(5), Gql::Boolean(true), Gql::List(vec![])] {
            assert!(!is_time(&value), "{value}");
        }
    }
}
