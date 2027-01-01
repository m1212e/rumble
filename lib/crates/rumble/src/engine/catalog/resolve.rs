//! Fills in what a host may leave out of its [`Catalog`]: the kinds and back
//! relations of `relations`, and the GraphQL names of enums.

use std::collections::{HashMap, HashSet};

use crate::engine::Error;

use super::{Catalog, CatalogBelongsTo, CatalogField, CatalogHasMany, CatalogModel, CatalogRelation};

/// Where a belongs-to field sits: its model and its index there.
type Place = (usize, usize);

struct Edge {
    model: usize,
    target: usize,
    relation: CatalogRelation,
}

/// Turns the `relations` of every model into fields.
pub(super) fn relations(catalog: &mut Catalog) -> Result<(), Error> {
    let positions: HashMap<String, usize> =
        catalog.models.iter().enumerate().map(|(i, model)| (model.name.clone(), i)).collect();
    let mut edges = Vec::new();
    for (model, m) in catalog.models.iter_mut().enumerate() {
        for relation in std::mem::take(&mut m.relations) {
            if relation.from.is_empty() || relation.from.len() != relation.to.len() {
                return Err(Error::new(format!(
                    "relation {}.{} has to join at least one column, and as many in `from` as in `to`",
                    m.name, relation.name
                )));
            }

            let target = positions.get(&relation.target).copied();
            let target = target.ok_or_else(|| Error::new(format!("unknown model `{}`", relation.target)))?;
            edges.push(Edge { model, target, relation });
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
            through: relation.through,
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
            through: relation.through,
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

    let mut types: Vec<&str> = vec![];
    for (ty, _) in &unnamed {
        if !types.contains(ty) {
            types.push(ty);
        }
    }

    let short = |ty: &str| format!("{}Enum", pascal(ty.split_once('.').map_or(ty, |(_, name)| name)));
    let long = |ty: &str| pascal(ty.split_once('.').map_or("", |(schema, _)| schema)) + &short(ty);
    let is_shared = |ty: &str| types.iter().filter(|other| short(other) == short(ty)).count() > 1;
    let name_of = |ty: &str| if is_shared(ty) { long(ty) } else { short(ty) };

    for name in types.iter().map(|ty| name_of(ty)) {
        let same: Vec<_> = types.iter().filter(|ty| name_of(ty) == name).map(|ty| format!("\"{ty}\"")).collect();
        if same.len() > 1 {
            return Err(Error::new(format!("the enums {} would share the GraphQL name {name}", same.join(" and "))));
        }
    }

    for (ty, name) in &mut unnamed {
        **name = name_of(ty);
    }

    Ok(())
}

/// `order_status` as `OrderStatus`.
fn pascal(s: &str) -> String {
    s.split(|c: char| !c.is_ascii_alphanumeric()).map(crate::engine::graphql::upper_first).collect()
}
