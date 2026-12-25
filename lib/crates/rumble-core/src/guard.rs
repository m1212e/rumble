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

/// The GraphQL tokens of `src` (names, numbers, strings, punctuators),
/// counting stops past `max`.
pub(crate) fn tokens(src: &str, max: usize) -> usize {
    let b = src.as_bytes();
    let (mut i, mut n) = (0, 0);
    while i < b.len() && n <= max {
        match b[i] {
            b' ' | b'\t' | b'\n' | b'\r' | b',' => i += 1,
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' if b[i..].starts_with(b"\"\"\"") => {
                n += 1;
                i += 3;

                while i < b.len() && !b[i..].starts_with(b"\"\"\"") {
                    i += if b[i..].starts_with(b"\\\"\"\"") { 4 } else { 1 };
                }

                i += 3;
            }
            b'"' => {
                n += 1;
                i += 1;

                while i < b.len() && b[i] != b'"' && b[i] != b'\n' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }

                i += 1;
            }
            b'.' if b[i..].starts_with(b"...") => {
                n += 1;
                i += 3;
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                n += 1;

                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
            }
            c if c.is_ascii_digit() || c == b'-' => {
                n += 1;
                i = number_end(b, i);
            }
            _ => {
                n += 1;
                i += 1;
            }
        }
    }

    n
}

/// Where the number starting at `start` ends, e.g. `-1.5e+3`. Only a digit
/// after the dot makes it part of the number: `1...F` is a number and a spread.
fn number_end(b: &[u8], start: usize) -> usize {
    let digits = |from: usize| from + b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let digit_at = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);

    let mut i = digits(start + 1);
    if b.get(i) == Some(&b'.') && digit_at(i + 1) {
        i = digits(i + 1);
    }

    if matches!(b.get(i), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(b.get(i + 1), Some(b'+' | b'-')));
        if digit_at(i + 1 + sign) {
            i = digits(i + 1 + sign);
        }
    }

    i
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
