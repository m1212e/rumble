//! GraphQL names of Rust names.

/// `first_name` as `firstName`.
pub fn camel_case(name: &str) -> String {
    let mut out = String::new();
    let mut upper = false;
    for c in name.trim_start_matches("r#").chars() {
        if c == '_' {
            upper = !out.is_empty();
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }

    out
}

/// `InProgress` as `IN_PROGRESS`, `HTTPError` as `HTTP_ERROR`.
pub fn screaming_snake_case(name: &str) -> String {
    let chars: Vec<char> = name.trim_start_matches("r#").chars().collect();
    let mut out = String::new();

    for (i, &c) in chars.iter().enumerate() {
        if i > 0 && starts_word(chars[i - 1], c, chars.get(i + 1)) {
            out.push('_');
        }

        out.extend(c.to_uppercase());
    }

    out
}

/// Whether a word starts at the capital `c`: after a small letter or a digit,
/// or as the last capital of an acronym (the `E` of `HTTPError`).
fn starts_word(before: char, c: char, after: Option<&char>) -> bool {
    if !c.is_uppercase() || before == '_' {
        return false;
    }

    !before.is_uppercase() || after.is_some_and(|c| c.is_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_camel_case() {
        for (rust, graphql) in [("title", "title"), ("first_name", "firstName"), ("r#type", "type"), ("_id", "id")] {
            assert_eq!(camel_case(rust), graphql);
        }
    }

    #[test]
    fn enum_values_are_split_at_words() {
        for (rust, graphql) in [
            ("Happy", "HAPPY"),
            ("InProgress", "IN_PROGRESS"),
            ("HTTPError", "HTTP_ERROR"),
            ("LoadHTTP", "LOAD_HTTP"),
            ("USD", "USD"),
            ("In_Progress", "IN_PROGRESS"),
            ("Utf8Text", "UTF8_TEXT"),
        ] {
            assert_eq!(screaming_snake_case(rust), graphql);
        }
    }
}
