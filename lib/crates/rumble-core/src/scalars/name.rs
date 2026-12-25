//! The `PersonName` scalar.

use serde_json::Value as Json;
use unicode_general_category::{GeneralCategory as G, get_general_category};
use unicode_normalization::UnicodeNormalization;

use crate::Error;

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

/// Without spaces around it, byte order marks included.
fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
}

/// Normalizes and validates a person's name, exactly as the `PersonName`
/// scalar does.
pub fn normalize_person_name(value: &Json) -> Result<String, Error> {
    let Json::String(raw) = value else {
        return Err(Error::new(format!("Name value is not a string: {}", super::shown(value))));
    };

    let mut s = String::new();
    let mut last_space = false;
    for c in raw.nfc().filter(|c| space(*c) || !invisible(*c)) {
        let c = match c {
            '\u{2018}' | '\u{2019}' | '\u{02BC}' | '\u{00B4}' | '`' => '\'',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            c => c,
        };

        if space(c) {
            if !last_space {
                s.push(' ');
            }

            last_space = true;
        } else {
            s.push(c);
            last_space = false;
        }
    }

    let s = trim(&s).replace(" - ", "-").replace(" -", "-").replace("- ", "-");
    let s = collapse_separators(&s);
    let s = trim(s.trim_matches(|c| c == '-' || c == '\'')).to_string();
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
fn collapse_separators(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if (c == '-' || c == '\'') && out.ends_with(c) {
            continue;
        }

        out.push(c);
    }

    out
}

/// Letter runs separated by one of space, apostrophe, hyphen, or a period
/// with an optional space; may end with a period.
fn valid_name(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let letters = |i: &mut usize| {
        let start = *i;
        while *i < chars.len() && letter(chars[*i]) {
            *i += 1;
        }

        *i > start
    };

    if !letters(&mut i) {
        return false;
    }

    while i < chars.len() {
        match chars[i] {
            ' ' | '\'' | '-' => i += 1,
            '.' => {
                i += 1;

                if i == chars.len() {
                    return true;
                }

                if chars[i] == ' ' {
                    i += 1;
                }
            }
            _ => return false,
        }

        if !letters(&mut i) {
            return false;
        }
    }

    true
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

        for bad in ["", "   ", "Jane/Doe", "Jane!", "A..B"] {
            assert!(n(bad).is_err(), "{bad}");
        }
    }
}
