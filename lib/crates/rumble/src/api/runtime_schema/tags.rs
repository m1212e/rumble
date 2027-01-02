//! What the comments of a schema say to rumble: `@name sales` what the API calls
//! a table or column, `@references reports.regions` where a column leads without
//! a foreign key. Everything else in a comment is for people.

use crate::engine::graphql::{is_internal, is_name};

/// The tags in one comment.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Tags {
    pub name: Option<String>,

    /// The table a column leads to: its schema, if it says one, and its name.
    pub references: Option<(Option<String>, String)>,
}

impl Tags {
    /// Reads a comment, or says what is wrong with it.
    pub fn of(comment: Option<&str>) -> Result<Self, String> {
        let mut tags = Self::default();
        let mut rest = comment.unwrap_or_default();
        while let Some((tag, after)) = next_tag(rest) {
            let after = after.trim_start();
            rest = match tag {
                "@name" => {
                    let (name, rest) = after.split_at(after.find(char::is_whitespace).unwrap_or(after.len()));
                    let is_second = tags.name.replace(checked(name)?).is_some();
                    once(is_second, tag)?;
                    rest
                }
                "@references" => {
                    let (table, rest) = table(after).ok_or("`@references` needs a table, like `reports.regions`")?;
                    once(tags.references.replace(table).is_some(), tag)?;
                    rest
                }
                _ => after,
            };
        }

        Ok(tags)
    }
}

fn once(is_second: bool, tag: &str) -> Result<(), String> {
    if is_second { Err(format!("its comment has `{tag}` twice")) } else { Ok(()) }
}

/// A name that someone chose, unlike those made of the names in the database.
pub(super) fn checked(name: &str) -> Result<String, String> {
    match name {
        "" => Err("`@name` in its comment says no name".into()),
        "AND" | "OR" | "NOT" | "THEN" => Err(format!("`{name}` is a word of filters")),
        _ if is_internal(name) || !is_name(name) => Err(format!("GraphQL can't have the name `{name}`")),
        _ => Ok(name.to_owned()),
    }
}

/// The next word that begins with `@`, and what comes after it.
fn next_tag(text: &str) -> Option<(&str, &str)> {
    let starts = |at: usize| text[..at].chars().next_back().is_none_or(char::is_whitespace);
    let (at, _) = text.match_indices('@').find(|(at, _)| starts(*at))?;
    let tag = &text[at..];
    Some(tag.split_at(tag.find(char::is_whitespace).unwrap_or(tag.len())))
}

/// `schema.table` or `table`, each maybe quoted, and what comes after it.
fn table(text: &str) -> Option<((Option<String>, String), &str)> {
    let (first, rest) = identifier(text)?;
    match rest.strip_prefix('.') {
        Some(rest) => identifier(rest).map(|(table, rest)| ((Some(first), table), rest)),
        None => Some(((None, first), rest)),
    }
}

/// A name as SQL writes it: in small letters unless it is quoted.
fn identifier(text: &str) -> Option<(String, &str)> {
    let Some(quoted) = text.strip_prefix('"') else {
        let end = text.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).unwrap_or(text.len());
        return (end > 0).then(|| (text[..end].to_lowercase(), &text[end..]));
    };

    let mut name = String::new();
    let mut chars = quoted.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' if chars.next_if(|(_, next)| *next == '"').is_some() => name.push('"'),
            '"' => return (!name.is_empty()).then(|| (name, &quoted[at + 1..])),
            c => name.push(c),
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(name: Option<&str>, references: Option<(Option<&str>, &str)>) -> Result<Tags, String> {
        let references = references.map(|(schema, table)| (schema.map(str::to_owned), table.to_owned()));
        Ok(Tags { name: name.map(str::to_owned), references })
    }

    #[test]
    fn tags_are_found_between_words() {
        assert_eq!(Tags::of(None), tags(None, None));
        assert_eq!(Tags::of(Some("Who to ask: me@name.example")), tags(None, None));
        assert_eq!(Tags::of(Some("@name sales")), tags(Some("sales"), None));
        assert_eq!(Tags::of(Some("Of a quarter.\n@name  sales\n@todo more")), tags(Some("sales"), None));

        let both = "@name region @references reports.Regions, the old ones";
        assert_eq!(Tags::of(Some(both)), tags(Some("region"), Some((Some("reports"), "regions"))));
        assert_eq!(Tags::of(Some("@references regions")), tags(None, Some((None, "regions"))));
        let quoted = r#"@references "My ""Schema""".Regions"#;
        assert_eq!(Tags::of(Some(quoted)), tags(None, Some((Some("My \"Schema\""), "regions"))));
    }

    #[test]
    fn mistakes_are_told() {
        for comment in [
            "@name",
            "@name ä",
            "@name a-b",
            "@name __a",
            "@name OR",
            "@name a @name b",
            "@references",
            "@references reports.",
            r#"@references "open"#,
            "@references a @references b",
        ] {
            assert!(Tags::of(Some(comment)).is_err(), "{comment}");
        }
    }
}
