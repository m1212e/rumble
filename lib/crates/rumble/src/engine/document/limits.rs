//! What a client's document may ask for at most.
//!
//! async-graphql 7 has limits, too, but they come after its parser and some of
//! its checks, which use the stack for every level, and which write out
//! fragments however often they double.

use async_graphql::parser::types::{ExecutableDocument, Field, Selection, SelectionSet};
use async_graphql::{Positioned, ServerError};

use super::{Result, refusal};
use crate::engine::Limits;

/// Brackets a document, or the value of a variable, may open inside of each
/// other. The parser and the checks behind it use the stack for every level,
/// so this holds with all limits lifted.
pub(super) const MAX_NESTING: usize = 64;

/// Selections a document may have once its fragments are written out, unless
/// the complexity limit allows more. Holds with all limits lifted, too.
const MAX_SELECTIONS: usize = 10_000;

/// The lists within a type of the schema. Each leads to types again.
const TYPE_LISTS: [&str; 4] = ["fields", "interfaces", "possibleTypes", "inputFields"];

/// How many [`TYPE_LISTS`] introspection may open inside of each other. Three
/// would multiply all fields of the schema with each other twice; GraphiQL
/// needs one. graphql-js has the same rule.
const MAX_TYPE_LISTS: usize = 2;

/// Goes through the tokens of a document without using the stack.
pub(super) fn check_nesting(text: &str) -> Result<()> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => depth = depth.saturating_sub(1),
            _ => {}
        }

        if depth > MAX_NESTING {
            return Err(refusal(format!("the document is nested deeper than {MAX_NESTING} levels")));
        }

        at = match bytes[at] {
            b'#' => line_end(bytes, at),
            b'"' => string_end(bytes, at).ok_or_else(|| refusal("a block string is not closed"))?,
            _ => at + 1,
        };
    }

    Ok(())
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    bytes[from..].iter().position(|b| matches!(b, b'\n' | b'\r')).map_or(bytes.len(), |length| from + length)
}

/// The end of the string that starts at `from`. One that is not closed ends
/// with its line, and the parser refuses it. `None` for a block that is not
/// closed: the parser takes its quotes for empty strings and goes on.
fn string_end(bytes: &[u8], from: usize) -> Option<usize> {
    let block = bytes[from..].starts_with(b"\"\"\"");
    let mut at = from + if block { 3 } else { 1 };
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if !block => at += 2,
            b'\\' if bytes[at..].starts_with(b"\\\"\"\"") => at += 4,
            b'"' if !block => return Some(at + 1),
            b'"' if bytes[at..].starts_with(b"\"\"\"") => return Some(at + 3),
            b'\n' | b'\r' if !block => return Some(at),
            _ => at += 1,
        }
    }

    (!block).then_some(bytes.len())
}

/// Refuses a document that asks for too much. Introspection has a bound of its
/// own in place of the depth and the complexity, as the query of every explorer
/// nests deeper than an API should allow for its data. `limits` are those for clients;
/// `None` for a document rumble wrote itself.
pub(crate) fn check_size(document: &ExecutableDocument, limits: Option<&Limits>) -> Result<()> {
    let max_complexity = limits.map_or(Some(usize::MAX), |limits| limits.max_complexity);
    let mut size = Size {
        document,
        max_directives: limits.and_then(|limits| limits.max_directives),
        max_selections: max_complexity.map_or(MAX_SELECTIONS, |max| max.saturating_mul(2).max(MAX_SELECTIONS)),
        selections: 0,
        fields: 0,
        aliases: 0,
        depth: 0,
        spreading: vec![],
    };

    for (_, operation) in document.operations.iter() {
        size.visit(&operation.node.selection_set, Place::default())?;
    }

    let (fields, aliases, depth) = (size.fields, size.aliases, size.depth);

    // unused ones are only refused later, by checks that follow them
    for fragment in document.fragments.values() {
        size.visit(&fragment.node.selection_set, Place::default())?;
    }

    if let Some(max) = limits.and_then(|limits| limits.max_aliases).filter(|max| aliases > *max) {
        return Err(refusal(format!("the document has more than {max} aliases")));
    }

    if max_complexity.is_some_and(|max| fields > max) {
        return Err(refusal("Query is too complex."));
    }

    if limits.and_then(|limits| limits.max_depth).is_some_and(|max| depth > max) {
        return Err(refusal("Query is nested too deep."));
    }

    Ok(())
}

/// Counts what a document asks for with its fragments written out, and stops
/// as soon as that is too much.
struct Size<'d> {
    document: &'d ExecutableDocument,
    max_directives: Option<usize>,
    max_selections: usize,
    selections: usize,
    fields: usize,
    aliases: usize,

    /// Of the deepest field.
    depth: usize,

    /// The fragments around a selection.
    spreading: Vec<&'d str>,
}

/// What is around a selection.
#[derive(Clone, Copy, Default)]
struct Place {
    /// The fields.
    depth: usize,

    /// The fields and fragments.
    nesting: usize,

    /// Within introspection: the [`TYPE_LISTS`].
    type_lists: Option<usize>,
}

impl Place {
    fn in_fragment(self) -> Self {
        Self { nesting: self.nesting + 1, ..self }
    }

    fn in_field(self, name: &str) -> Self {
        let type_lists = match self.type_lists {
            Some(lists) => Some(lists + usize::from(TYPE_LISTS.contains(&name))),
            None => ["__schema", "__type"].contains(&name).then_some(0),
        };

        Self { depth: self.depth + 1, nesting: self.nesting + 1, type_lists }
    }
}

impl<'d> Size<'d> {
    fn visit(&mut self, set: &'d Positioned<SelectionSet>, place: Place) -> Result<()> {
        if place.nesting > MAX_NESTING {
            return Err(refusal(format!("the document is nested deeper than {MAX_NESTING} levels")));
        }

        for selection in &set.node.items {
            self.selections += 1;
            if self.selections > self.max_selections {
                return Err(refusal("Query is too complex."));
            }

            match &selection.node {
                Selection::Field(field) => {
                    let within = place.in_field(&field.node.name.node);
                    self.count(field, within)?;
                    self.visit(&field.node.selection_set, within)?;
                }
                Selection::InlineFragment(fragment) => self.visit(&fragment.node.selection_set, place.in_fragment())?,
                Selection::FragmentSpread(spread) => {
                    let name = spread.node.fragment_name.node.as_str();
                    // an unknown one is refused by the checks
                    let Some(fragment) = self.document.fragments.get(name) else { continue };
                    if self.spreading.contains(&name) {
                        return Err(ServerError::new(format!("Cannot spread fragment \"{name}\""), Some(spread.pos)));
                    }

                    self.spreading.push(name);
                    self.visit(&fragment.node.selection_set, place.in_fragment())?;
                    self.spreading.pop();
                }
            }
        }

        Ok(())
    }

    /// Counts a field; `within` is the place of its selections.
    fn count(&mut self, field: &Positioned<Field>, within: Place) -> Result<()> {
        self.check_directives(field)?;
        self.aliases += usize::from(field.node.alias.is_some());
        match within.type_lists {
            Some(lists) if lists > MAX_TYPE_LISTS => return Err(refusal("Introspection is nested too deep.")),
            Some(_) => {}
            None => {
                self.fields += 1;
                self.depth = self.depth.max(within.depth);
            }
        }

        Ok(())
    }

    fn check_directives(&self, field: &Positioned<Field>) -> Result<()> {
        match self.max_directives {
            Some(max) if field.node.directives.len() > max => {
                let name = &field.node.name.node;
                let message = format!("The number of directives on the field `{name}` cannot be greater than `{max}`");
                Err(ServerError::new(message, Some(field.pos)))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_brackets_outside_of_texts() {
        let deep = "[".repeat(MAX_NESTING + 1);
        assert!(check_nesting(&format!("{{ a(b: {deep}")).is_err());
        assert!(check_nesting(&format!("{{ a(b: \"{deep}\") }}")).is_ok());
        assert!(check_nesting(&format!("{{ a(b: \"\\\"{deep}\") }}")).is_ok());
        assert!(check_nesting(&format!("{{ a(b: \"\"\"\n\" \\\"\"\" {deep}\n\"\"\") }}")).is_ok());
        assert!(check_nesting(&format!("{{ a # {deep}\n b }}")).is_ok());
        assert!(check_nesting(&format!("{{ a(b: \"\") c(d: {deep}")).is_err());
        assert!(check_nesting(&"{ a(b: [1]) } ".repeat(200)).is_ok());
    }
}
