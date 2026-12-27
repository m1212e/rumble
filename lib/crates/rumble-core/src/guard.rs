//! Document limits async-graphql lacks: tokens (checked before parsing)
//! and aliases.

use std::sync::Arc;

use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory, NextParseQuery};
use async_graphql::parser::types::{ExecutableDocument, Selection, SelectionSet};
use async_graphql::{ServerError, ServerResult, Variables};

#[derive(Clone)]
pub(crate) struct Guard {
    pub max_tokens: Option<usize>,
    pub max_aliases: Option<usize>,
}

impl ExtensionFactory for Guard {
    fn create(&self) -> Arc<dyn Extension> {
        Arc::new(self.clone())
    }
}

#[async_trait::async_trait]
impl Extension for Guard {
    async fn parse_query(
        &self,
        ctx: &ExtensionContext<'_>,
        query: &str,
        variables: &Variables,
        next: NextParseQuery<'_>,
    ) -> ServerResult<ExecutableDocument> {
        if let Some(max) = self.max_tokens
            && tokens(query, max) > max
        {
            return Err(ServerError::new(format!("the document has more than {max} tokens"), None));
        }

        let doc = next.run(ctx, query, variables).await?;
        if let Some(max) = self.max_aliases {
            let n = doc.operations.iter().map(|(_, op)| aliases(&op.node.selection_set.node)).sum::<usize>()
                + doc.fragments.values().map(|f| aliases(&f.node.selection_set.node)).sum::<usize>();

            if n > max {
                return Err(ServerError::new(format!("the document has more than {max} aliases"), None));
            }
        }

        Ok(doc)
    }
}

fn aliases(set: &SelectionSet) -> usize {
    set.items
        .iter()
        .map(|s| match &s.node {
            Selection::Field(f) => usize::from(f.node.alias.is_some()) + aliases(&f.node.selection_set.node),
            Selection::InlineFragment(f) => aliases(&f.node.selection_set.node),
            Selection::FragmentSpread(_) => 0,
        })
        .sum()
}

/// The GraphQL tokens of `document` (names, numbers, strings, punctuators),
/// counting stops past `max`.
pub(crate) fn tokens(document: &str, max: usize) -> usize {
    let mut rest = document.as_bytes();
    let mut count = 0;
    while !rest.is_empty() && count <= max {
        let ignored = ignored_length(rest);
        let length = if ignored > 0 { ignored } else { token_length(rest) };
        count += usize::from(ignored == 0);
        // a string that is not closed ends past the document
        rest = rest.get(length..).unwrap_or_default();
    }

    count
}

/// The length of what stands before the next token: a separator or a comment.
fn ignored_length(rest: &[u8]) -> usize {
    match rest[0] {
        b' ' | b'\t' | b'\n' | b'\r' | b',' => 1,
        b'#' => length_while(rest, |c| c != b'\n'),
        _ => 0,
    }
}

fn token_length(rest: &[u8]) -> usize {
    match rest[0] {
        b'"' if rest.starts_with(b"\"\"\"") => block_string_length(rest),
        b'"' => string_length(rest),
        b'.' if rest.starts_with(b"...") => 3,
        c if c.is_ascii_alphabetic() || c == b'_' => length_while(rest, |c| c.is_ascii_alphanumeric() || c == b'_'),
        c if c.is_ascii_digit() || c == b'-' => number_length(rest),
        _ => 1,
    }
}

fn length_while(rest: &[u8], belongs: impl Fn(u8) -> bool) -> usize {
    rest.iter().take_while(|c| belongs(**c)).count()
}

fn block_string_length(rest: &[u8]) -> usize {
    let mut end = 3;
    while end < rest.len() && !rest[end..].starts_with(b"\"\"\"") {
        end += if rest[end..].starts_with(b"\\\"\"\"") { 4 } else { 1 };
    }

    end + 3
}

/// A string ends at its line, also when it is not closed.
fn string_length(rest: &[u8]) -> usize {
    let mut end = 1;
    while end < rest.len() && rest[end] != b'"' && rest[end] != b'\n' {
        end += if rest[end] == b'\\' { 2 } else { 1 };
    }

    end + 1
}

/// The length of a number, e.g. `-1.5e+3`. Only a digit after the dot makes it
/// part of the number: `1...F` is a number and a spread.
fn number_length(rest: &[u8]) -> usize {
    let digits_end = |from: usize| from + rest[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let digit_at = |at: usize| rest.get(at).is_some_and(u8::is_ascii_digit);

    let mut end = digits_end(1);
    if rest.get(end) == Some(&b'.') && digit_at(end + 1) {
        end = digits_end(end + 1);
    }

    if matches!(rest.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(rest.get(end + 1), Some(b'+' | b'-')));
        if digit_at(end + 1 + sign) {
            end = digits_end(end + 1 + sign);
        }
    }

    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_tokens() {
        assert_eq!(tokens("{ a }", 100), 3);
        assert_eq!(tokens("query Q($x: Int = -1.5e+3) { a(s: \"x, y\") ...F # comment\n }", 100), 20);
        assert_eq!(tokens(r#"{ a(s: """long " "" text""") }"#, 100), 8);
        assert_eq!(tokens(&"{ a ".repeat(1000), 50), 51);
        // tokens need no space between them
        assert_eq!(tokens("{a...F...F}", 100), 7);
        assert_eq!(tokens("[1-1-1 1.5-2e3...F]", 100), 9);
        assert_eq!(tokens("-", 100), 1);
        assert_eq!(tokens("1.", 100), 2);
    }
}
