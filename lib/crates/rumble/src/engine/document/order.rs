//! Puts the fields of a response in the order they were asked for, as the spec
//! says. async-graphql adds each once it is there, so those that wait for
//! something come last.

use async_graphql::indexmap::IndexMap;
use async_graphql::parser::types::{Field, Selection, SelectionSet};
use async_graphql::{Name, Value};

/// Sorts what `set` selected, which has no fragments left.
pub(super) fn sort(data: &mut Value, set: &SelectionSet) {
    match data {
        Value::List(items) => items.iter_mut().for_each(|item| sort(item, set)),
        Value::Object(fields) => {
            if !fields.keys().eq(selected(set).map(key)) {
                *fields = sorted(std::mem::take(fields), set);
            }

            for field in selected(set).filter(|field| !field.selection_set.node.items.is_empty()) {
                if let Some(value) = fields.get_mut(key(field)) {
                    sort(value, &field.selection_set.node);
                }
            }
        }
        _ => {}
    }
}

/// Fields that failed are missing.
fn sorted(mut fields: IndexMap<Name, Value>, set: &SelectionSet) -> IndexMap<Name, Value> {
    selected(set).filter_map(|field| fields.swap_remove_entry(key(field))).collect()
}

fn selected(set: &SelectionSet) -> impl Iterator<Item = &Field> {
    set.items.iter().filter_map(|selection| match &selection.node {
        Selection::Field(field) => Some(&field.node),
        _ => None,
    })
}

fn key(field: &Field) -> &Name {
    &field.response_key().node
}
