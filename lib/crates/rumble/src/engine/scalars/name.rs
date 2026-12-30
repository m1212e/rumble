//! The `PersonName` scalar.

use serde_json::Value as Json;
use unicode_general_category::{GeneralCategory as G, get_general_category};
use unicode_normalization::UnicodeNormalization;

use crate::engine::Error;

const MAX_NAME_LENGTH: usize = 200;

fn letter(c: char) -> bool {
    matches!(
        get_general_category(c),
        G::UppercaseLetter
            | G::LowercaseLetter
            | G::TitlecaseLetter
            | G::ModifierLetter
            | G::OtherLetter
            | G::NonspacingMark
            | G::SpacingMark
            | G::EnclosingMark
    )
}

fn invisible(c: char) -> bool {
    matches!(get_general_category(c), G::Control | G::Format)
}

/// A space of any width, a tab or a line break.
fn space(c: char) -> bool {
    get_general_category(c) == G::SpaceSeparator || c.is_whitespace()
}

/// The plain form of typographic apostrophes, dashes and spaces.
fn plain(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{02BC}' | '\u{00B4}' | '`' => '\'',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        c if space(c) => ' ',
        c => c,
    }
}

/// Normalizes and validates a person's name, exactly as the `PersonName`
/// scalar does.
pub fn normalize_person_name(value: &Json) -> Result<String, Error> {
    let Json::String(raw) = value else {
        return Err(Error::new(format!("Name value is not a string: {}", super::shown(value))));
    };

    let s: String = raw.nfc().filter(|c| space(*c) || !invisible(*c)).map(plain).collect();
    let words: Vec<&str> = s.split(' ').filter(|word| !word.is_empty()).collect();
    let s = without_repeats(&words.join(" ").replace(" -", "-").replace("- ", "-"));
    let s = s.trim_matches(['-', '\'']).trim().to_owned();
    if s.is_empty() {
        return Err(Error::new("Name must not be empty."));
    }

    if s.encode_utf16().count() > MAX_NAME_LENGTH {
        return Err(Error::new(format!("Name must not be longer than {MAX_NAME_LENGTH} characters.")));
    }

    if !valid_name(&s) {
        return Err(Error::new(format!(
            "Invalid name: {raw}. Names may only contain letters and the separators space, apostrophe, hyphen and period, and may not start with or repeat a separator."
        )));
    }

    Ok(s)
}

/// `--` and `''` become one.
fn without_repeats(s: &str) -> String {
    let mut chars: Vec<char> = s.chars().collect();
    chars.dedup_by(|c, before| c == before && matches!(c, '-' | '\''));
    chars.into_iter().collect()
}

/// Letter runs separated by one of space, apostrophe, hyphen, or a period
/// with an optional space; may end with a period.
fn valid_name(s: &str) -> bool {
    let s = s.strip_suffix('.').unwrap_or(s).replace(". ", ".");
    s.split([' ', '\'', '-', '.']).all(|part| !part.is_empty() && part.chars().all(letter))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn n(s: &str) -> Result<String, Error> {
        normalize_person_name(&json!(s))
    }

    #[test]
    fn names() {
        assert_eq!(n("  Jane   Doe ").unwrap(), "Jane Doe");
        assert_eq!(n("Jane\tvan\r\nDoe\u{200B}").unwrap(), "Jane van Doe");
        assert_eq!(n("O\u{2019}Brien").unwrap(), "O'Brien");
        assert_eq!(n("Marie \u{2013} Claire").unwrap(), "Marie-Claire");
        assert_eq!(n("J.R.R. Tolkien").unwrap(), "J.R.R. Tolkien");
        assert_eq!(n("Jr.").unwrap(), "Jr.");
        assert_eq!(n("'Ana - - Maria''s-").unwrap(), "Ana-Maria's");

        for bad in ["", "   ", "Jane/Doe", "Jane!", "A..B", ".", "A.  .B", "A..", "1a"] {
            assert!(n(bad).is_err(), "{bad}");
        }
    }
}
