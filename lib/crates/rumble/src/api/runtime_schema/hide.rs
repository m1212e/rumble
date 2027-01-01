//! Keeps columns that the caller can't read out of what shows the whole API, and
//! of what chooses the fields itself: introspection, REST and MCP. They stay in
//! the models under names for rumble alone, as rules may still ask for them.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::table::Table;

/// A field: the name of its table, and its own.
type Place = (String, String);

/// Hides what is not in `shown`: of every table there, its columns but those of
/// the key, which clients need to tell rows apart, and the relations over hidden
/// ones. Tables without an entry show all.
pub(super) fn hide(tables: &mut [Table], shown: &HashMap<String, BTreeSet<String>>) {
    let mut hidden: HashSet<Place> = HashSet::new();
    for table in tables.iter() {
        let Some(shown) = shown.get(&table.name) else { continue };
        let references = table.references.iter().filter(|(name, _)| shown.contains(*name));
        let joined: HashSet<&String> = references.flat_map(|(_, columns)| columns).collect();
        let columns = table.fields.iter().filter(|field| {
            let is_shown = |column| shown.contains(column) || shown.contains(&field.name) || joined.contains(column);
            field.column.as_ref().is_some_and(|column| !is_shown(column))
        });
        hidden.extend(columns.filter(|field| !field.primary_key).map(|field| place(&table.model, &field.name)));
    }

    hide_relations(tables, &mut hidden);
    for table in tables {
        let model = table.model.clone();
        for field in &mut table.fields {
            rename(&hidden, &model, &mut field.name);
            if let Some(there) = &mut field.belongs_to {
                there.key.iter_mut().for_each(|name| rename(&hidden, &model, name));
                there.references.iter_mut().for_each(|name| rename(&hidden, &there.target, name));
            }

            if let Some(back) = &mut field.has_many {
                rename(&hidden, &back.target, &mut back.pair);
            }
        }
    }
}

/// Who sees a relation learns which rows have the same values in the columns it
/// joins.
fn hide_relations(tables: &[Table], hidden: &mut HashSet<Place>) {
    let fields = || tables.iter().flat_map(|table| table.fields.iter().map(move |field| (&table.model, field)));
    let forward: Vec<Place> = fields()
        .filter(|(model, field)| {
            field.belongs_to.as_ref().is_some_and(|there| {
                there.key.iter().any(|name| hidden.contains(&place(model, name)))
                    || there.references.iter().any(|name| hidden.contains(&place(&there.target, name)))
            })
        })
        .map(|(model, field)| place(model, &field.name))
        .collect();
    hidden.extend(forward);

    let back = fields().filter(|(_, field)| {
        field.has_many.as_ref().is_some_and(|back| hidden.contains(&place(&back.target, &back.pair)))
    });
    let back: Vec<Place> = back.map(|(model, field)| place(model, &field.name)).collect();
    hidden.extend(back);
}

fn place(model: &str, field: &str) -> Place {
    (model.to_owned(), field.to_owned())
}

/// Gives a hidden field the name that [`is_internal`](crate::engine::graphql::is_internal).
fn rename(hidden: &HashSet<Place>, model: &str, name: &mut String) {
    if hidden.contains(&place(model, name)) {
        *name = format!("__{name}");
    }
}
