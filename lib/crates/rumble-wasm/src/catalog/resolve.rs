//! Fills in what a host may leave out of its [`Catalog`]: the kinds and back
//! relations of `relations`, and the GraphQL names of enums.

use std::collections::HashSet;

use super::*;

/// Where a belongs-to field sits: its model and its index there.
type Place = (usize, usize);

struct Edge {
    model: usize,
    target: usize,
    relation: CatalogRelation,
}

/// Turns the `relations` of every model into fields.
pub(super) fn relations(catalog: &mut Catalog) -> Result<(), Error> {
    let names = Names::of(catalog);
    let mut edges = Vec::new();
    for (model, m) in catalog.models.iter_mut().enumerate() {
        for relation in std::mem::take(&mut m.relations) {
            if relation.from.is_empty() || relation.from.len() != relation.to.len() {
                return Err(Error::new(format!(
                    "relation {}.{} has to join at least one column, and as many in `from` as in `to`",
                    m.name, relation.name
                )));
            }

            edges.push(Edge { model, target: names.model(&relation.target)?.0, relation });
        }
    }

    // a `one` belongs to its target, unless it goes from a primary key to a non key
    let (belongs_to, has): (Vec<_>, Vec<_>) = edges.into_iter().partition(|e| {
        let from_key = is_key(&catalog.models[e.model], &e.relation.from);
        !e.relation.many && (!from_key || is_key(&catalog.models[e.target], &e.relation.to))
    });

    // first, so the has relations can name their pair
    for Edge { model, relation, .. } in belongs_to {
        let model = &mut catalog.models[model];
        model.fields.push(CatalogField {
            name: relation.name,
            // a key shared by both tables: the other row may not exist
            nullable: relation.optional || is_key(model, &relation.from),
            belongs_to: Some(CatalogBelongsTo { target: relation.target, key: relation.from, references: relation.to }),
            ..Default::default()
        });
    }

    let mut paired = HashSet::new();
    for edge in has {
        let pair = back_relation(catalog, &edge, &mut paired);
        let Edge { model, relation, .. } = edge;
        let has = Some(CatalogHasMany { target: relation.target, pair, required: !relation.optional });
        let (has_many, has_one) = if relation.many { (has, None) } else { (None, has) };
        catalog.models[model].fields.push(CatalogField {
            name: relation.name,
            has_many,
            has_one,
            ..Default::default()
        });
    }

    Ok(())
}

/// The belongs-to of the target over the same columns. Each pairs with one
/// relation only; without one left, the target gets a hidden one.
fn back_relation(catalog: &mut Catalog, edge: &Edge, paired: &mut HashSet<Place>) -> String {
    let Edge { model, target, relation } = edge;
    let from = catalog.models[*model].name.clone();
    let fields = &mut catalog.models[*target].fields;
    let back = CatalogBelongsTo { target: from, key: relation.to.clone(), references: relation.from.clone() };

    let index = (0..fields.len())
        .find(|i| {
            fields[*i].belongs_to.as_ref().is_some_and(|b| same_join(b, &back)) && !paired.contains(&(*target, *i))
        })
        .unwrap_or_else(|| {
            let name = format!("__{}_{}", back.target, relation.name);
            fields.push(CatalogField { name, belongs_to: Some(back), ..Default::default() });
            fields.len() - 1
        });

    paired.insert((*target, index));
    fields[index].name.clone()
}

/// Whether both join the same columns of the same models, in any order.
fn same_join(a: &CatalogBelongsTo, b: &CatalogBelongsTo) -> bool {
    a.target == b.target && pairs(a) == pairs(b)
}

fn pairs(relation: &CatalogBelongsTo) -> HashSet<(&String, &String)> {
    relation.key.iter().zip(&relation.references).collect()
}

/// Whether `columns` are the primary key, all of it and in any order.
fn is_key(model: &CatalogModel, columns: &[String]) -> bool {
    let key: HashSet<&String> = model.fields.iter().filter(|f| f.primary_key).map(|f| &f.name).collect();
    key == columns.iter().collect()
}

/// Names the enums that have no GraphQL name after their database name. Those
/// that would share one, in different Postgres schemas, get their schema's
/// name in front.
pub(super) fn enum_names(catalog: &mut Catalog) -> Result<(), Error> {
    let mut unnamed: Vec<(&str, &mut String)> = catalog
        .models
        .iter_mut()
        .flat_map(|m| &mut m.fields)
        .filter_map(|f| Some((f.ty.as_deref()?.trim_end_matches("[]"), &mut f.enum_.as_mut()?.name)))
        .filter(|(_, name)| name.is_empty())
        .collect();

    // database type and GraphQL name, once per type
    let mut names: Vec<(String, String)> = Vec::new();
    for (ty, _) in &unnamed {
        if !names.iter().any(|(t, _)| t == ty) {
            let name = ty.split_once('.').map_or(*ty, |(_, name)| name);
            names.push((ty.to_string(), format!("{}Enum", pascal(name))));
        }
    }

    let shared = |names: &[(String, String)], name: &str| names.iter().filter(|(_, n)| n == name).count() > 1;
    let first = names.clone();
    for (ty, name) in &mut names {
        if shared(&first, name) {
            let schema = ty.split_once('.').map_or("", |(schema, _)| schema);
            *name = pascal(schema) + name;
        }
    }

    if let Some((_, name)) = names.iter().find(|(_, name)| shared(&names, name)) {
        let types: Vec<_> = names.iter().filter(|(_, n)| n == name).map(|(ty, _)| format!("\"{ty}\"")).collect();
        return Err(Error::new(format!("the enums {} would share the GraphQL name {name}", types.join(" and "))));
    }

    for (ty, name) in &mut unnamed {
        if let Some((_, n)) = names.iter().find(|(t, _)| t == ty) {
            name.clone_from(n);
        }
    }

    Ok(())
}

/// `order_status` as `OrderStatus`.
fn pascal(s: &str) -> String {
    s.split(|c: char| !c.is_ascii_alphanumeric()).map(rumble_core::graphql::upper_first).collect()
}
