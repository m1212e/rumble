//! The fields a request selects below a custom field, for its resolver.

use std::collections::BTreeMap;

use async_graphql::SelectionField;

/// The fields a client selected, and those below each of them. They have the names
/// of the schema. What is selected twice, under two aliases, is here once with the
/// fields of both, and what `@skip` or `@include` leaves out is not here.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection(BTreeMap<String, Selection>);

impl Selection {
    pub(crate) fn below(field: &SelectionField<'_>) -> Self {
        let mut selection = Self::default();
        selection.add_below(field);
        selection
    }

    fn add_below(&mut self, field: &SelectionField<'_>) {
        // `__typename` is no field of the app
        for child in field.selection_set().filter(|child| !child.name().starts_with("__")) {
            self.0.entry(child.name().to_owned()).or_default().add_below(&child);
        }
    }

    /// Whether the field is selected.
    pub fn has(&self, field: &str) -> bool {
        self.0.contains_key(field)
    }

    /// What is selected below the field; nothing if it isn't selected itself.
    pub fn of(&self, field: &str) -> &Self {
        static NOTHING: Selection = Selection(BTreeMap::new());
        self.0.get(field).unwrap_or(&NOTHING)
    }

    /// The names of the selected fields, in alphabetical order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}
