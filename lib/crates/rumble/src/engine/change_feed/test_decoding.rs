//! Reads what the `test_decoding` plugin writes about changes. It is the one
//! plugin that every Postgres ships with and that writes text, and no crate
//! reads it.

use crate::engine::pubsub::ChangeKind;

pub(super) type Tuple<'a> = Vec<(&'a str, String)>;

/// What one line of `test_decoding` says.
pub(super) struct Line<'a> {
    /// Schema and name; only a truncate has several.
    pub tables: Vec<(&'a str, &'a str)>,

    /// `None`: truncate.
    pub kind: Option<ChangeKind>,

    /// The rows' values: for deletes the old key, for updates of the key the
    /// old key and the new row.
    pub rows: Vec<Tuple<'a>>,
}

/// Reads `table public.posts: UPDATE: id[text]:'p1' title[text]:'x'`, or
/// `table public.posts, public.tags: TRUNCATE: (no-flags)`.
pub(super) fn parse_line(line: &str) -> Option<Line<'_>> {
    let (names, rest) = line.strip_prefix("table ")?.split_once(": ")?;
    let tables = names
        .split(", ")
        .map(|name| name.rsplit_once('.').map(|(schema, table)| (schema.trim_matches('"'), table.trim_matches('"'))))
        .collect::<Option<_>>()?;

    let (op, tuple) = rest.split_once(':').unwrap_or((rest, ""));
    let kind = match op {
        "INSERT" => Some(ChangeKind::Insert),
        "UPDATE" => Some(ChangeKind::Update),
        "DELETE" => Some(ChangeKind::Delete),
        "TRUNCATE" => None,
        _ => return None,
    };

    // an update of the key prints `old-key: … new-tuple: …`: both rows changed
    let rows = match tuple.trim_start().strip_prefix("old-key:").and_then(|t| t.split_once("new-tuple:")) {
        Some((old, new)) => vec![parse_tuple(old), parse_tuple(new)],
        None => vec![parse_tuple(tuple)],
    };

    Some(Line { tables, kind, rows })
}

/// `id[text]:'p1' n[integer]:3 note[text]:null` as names and value texts.
fn parse_tuple(mut s: &str) -> Tuple<'_> {
    let mut out = Vec::new();
    loop {
        s = s.trim_start();

        let Some(open) = s.find('[') else { return out };
        let name = s[..open].trim_matches('"');
        let Some(close) = s[open..].find("]:") else { return out };
        s = &s[open + close + 2..];

        let (value, rest) = match s.strip_prefix('\'') {
            Some(quoted) => parse_quoted(quoted),
            None => {
                let (raw, rest) = s.split_at(s.find(' ').unwrap_or(s.len()));
                ((raw != "null").then(|| raw.to_owned()), rest)
            }
        };

        out.extend(value.map(|value| (name, value)));
        s = rest;
    }
}

/// The text up to the closing quote, `''` being a quote in it, and the rest.
fn parse_quoted(quoted: &str) -> (Option<String>, &str) {
    let mut value = String::new();
    let mut rest = quoted;
    while let Some((text, after)) = rest.split_once('\'') {
        value.push_str(text);

        let Some(more) = after.strip_prefix('\'') else { return (Some(value), after) };
        value.push('\'');
        rest = more;
    }

    (Some(value + rest), "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_decoded_lines() {
        let line = parse_line(
            "table public.posts: UPDATE: id[text]:'it''s 1' title[character varying]:'a b' n[integer]:3 x[text]:null",
        )
        .unwrap();

        assert_eq!((line.tables, line.kind), (vec![("public", "posts")], Some(ChangeKind::Update)));
        assert_eq!(line.rows[0], [("id", "it's 1".to_string()), ("title", "a b".into()), ("n", "3".into())]);

        let line =
            parse_line("table public.posts: UPDATE: old-key: id[text]:'p1' new-tuple: id[text]:'p9' title[text]:'x'")
                .unwrap();

        assert_eq!(line.kind, Some(ChangeKind::Update));
        assert_eq!((line.rows[0][0].1.as_str(), line.rows[1][0].1.as_str()), ("p1", "p9"));
        assert!(parse_line("BEGIN").is_none());
    }

    #[test]
    fn a_truncate_names_every_table() {
        let line = parse_line("table public.posts, other.\"Tags\": TRUNCATE: (no-flags)").unwrap();
        assert_eq!((line.tables, line.kind), (vec![("public", "posts"), ("other", "Tags")], None));
    }

    #[test]
    fn reads_quotes_in_values() {
        let read = |text| parse_quoted(text);
        assert_eq!(read("a' b"), (Some("a".into()), " b"));
        assert_eq!(read("''a''''b'"), (Some("'a''b".into()), ""));
        assert_eq!(read("cut off"), (Some("cut off".into()), ""));
    }
}
