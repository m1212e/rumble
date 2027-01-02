//! What the API has of an entity: its type, the filter and the order that go with
//! it, and the queries for its rows and their number. They are called like those of a
//! table made at runtime.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value as Json;

use super::entity::{Entities, Entity, EntityOrder, EntityQuery};
use super::tags;
use crate::api::{BoxFuture, Error};
use crate::engine::graphql::{THEN, lower_first, order_name, upper_first, where_name};
use crate::engine::types::{InputType, ObjectType, TypedName};
use crate::engine::{Builder, CustomField, Output, ResolveParams};

/// The types a field can have, one or a list of them.
const TYPES: [&str; 9] = ["String", "Int", "BigInt", "Float", "Decimal", "Boolean", "JSON", "DateTime", "Date"];

/// Why the API can't have an entity as the app describes it.
pub(super) fn problem(entity: &Entity) -> Option<String> {
    let mut seen = HashSet::new();
    let names = entity.fields.iter().map(|field| &field.name);
    for name in names.chain(entity.relations.iter().map(|relation| &relation.name)) {
        if let Err(problem) = tags::checked(name) {
            return Some(problem);
        }

        if !seen.insert(name) {
            return Some(format!("it has `{name}` twice"));
        }
    }

    if seen.is_empty() {
        return Some("it has no fields".into());
    }

    let unknown = entity.fields.iter().find(|field| !is_type(&field.ty));
    let unknown = unknown.map(|field| (&field.name, &field.ty));
    unknown.map(|(name, ty)| format!("`{name}` has the type `{ty}`, a field has one of {}", TYPES.join(", ")))
}

/// Whether `ty` is one of [`TYPES`] or a list of it, each with a `!` or without.
fn is_type(ty: &str) -> bool {
    let nullable = |ty: &str| ty.strip_suffix('!').unwrap_or(ty).to_owned();
    let outer = nullable(ty);
    let item = outer.strip_prefix('[').and_then(|ty| ty.strip_suffix(']')).map(nullable);
    TYPES.contains(&item.unwrap_or(outer).as_str())
}

/// Adds `entities` to the API, all of whose relations lead to another of them.
pub(super) fn implement(b: &mut Builder, entities: &[Entity], app: &Entities) {
    for entity in entities {
        let types = &mut b.schema.types;
        for input in [filter(entity), order(entity)] {
            types.inputs.insert(input.name.clone(), input);
        }

        let ty = object(entity);
        types.objects.insert(ty.name.clone(), ty);
        b.schema.query_fields.extend([false, true].map(|count| query(entity, app, count)));
    }
}

fn type_name(entity: &Entity) -> String {
    upper_first(&entity.name)
}

fn object(entity: &Entity) -> ObjectType {
    let fields = entity.fields.iter().map(|field| TypedName::new(&field.name, &field.ty));
    let relations =
        entity.relations.iter().map(|relation| TypedName::new(&relation.name, upper_first(&relation.target)));
    ObjectType { name: type_name(entity), description: entity.about.clone(), fields: fields.chain(relations).collect() }
}

/// The fields that hold one value, each with its type.
fn values(entity: &Entity) -> impl Iterator<Item = (&String, &str)> {
    let fields = entity.fields.iter().filter(|field| !field.ty.contains('['));
    fields.map(|field| (&field.name, field.ty.trim_end_matches('!')))
}

fn filter(entity: &Entity) -> InputType {
    let name = where_name(&type_name(entity));
    let values = values(entity).map(|(name, ty)| TypedName::new(name, where_name(ty)));
    let relations = entity.relations.iter();
    let relations = relations.map(|one| TypedName::new(&one.name, where_name(&upper_first(&one.target))));
    let combined = [("AND", format!("[{name}!]")), ("OR", format!("[{name}!]")), ("NOT", name.clone())];
    let fields = values.chain(relations).chain(combined.map(|(name, ty)| TypedName::new(name, ty))).collect();
    InputType { name, description: None, fields, validate: None }
}

fn order(entity: &Entity) -> InputType {
    let name = order_name(&type_name(entity));
    let values = values(entity).map(|(name, _)| TypedName::new(name, "SortingParameter"));
    let fields = values.chain([TypedName::new(THEN, &name)]).collect();
    InputType { name, description: None, fields, validate: None }
}

/// The query for its rows, or for their number.
fn query(entity: &Entity, app: &Entities, count: bool) -> CustomField {
    let (field, ty) = (lower_first(&entity.name), type_name(entity));
    let filter = TypedName::new("where", where_name(&ty));
    let of_list = [("orderBy", order_name(&ty)), ("limit", "Int".into()), ("offset", "Int".into())];
    let of_list = of_list.map(|(name, ty)| TypedName::new(name, ty));
    let (name, output, args) = if count {
        (format!("{field}Count"), "Int!".to_owned(), vec![filter])
    } else {
        (field, format!("[{ty}!]!"), [filter].into_iter().chain(of_list).collect())
    };

    let (app, entity) = (app.clone(), entity.name.clone());
    let resolve = move |params: ResolveParams| -> BoxFuture<Result<_, Error>> {
        let (app, query) = (app.clone(), asked(&entity, count, &params));
        Box::pin(async move { Ok(app.load(params, query?).await?.into()) })
    };

    CustomField { name, output: Output::Type(output), args, description: None, resolve: Arc::new(resolve), mcp: false }
}

fn asked(entity: &str, count: bool, params: &ResolveParams) -> Result<EntityQuery, Error> {
    let number = |name: &str| match &params.args[name] {
        Json::Null => Ok(None),
        number => number.as_u64().map(Some).ok_or_else(|| Error::bad_request(format!("`{name}` can't be negative"))),
    };

    let most = params.session.default_limit().and_then(|most| u64::try_from(most).ok());
    Ok(EntityQuery {
        entity: entity.to_owned(),
        count,
        filter: params.args["where"].clone(),
        order_by: order_of(&params.args["orderBy"]),
        limit: if count { None } else { number("limit")?.into_iter().chain(most).min() },
        offset: number("offset")?.unwrap_or_default(),
    })
}

/// The fields of an `orderBy` in their order, then those of its `THEN`.
fn order_of(mut order: &Json) -> Vec<EntityOrder> {
    let mut all = Vec::new();
    while let Json::Object(fields) = order {
        let set = fields.iter().filter(|(name, direction)| *name != THEN && !direction.is_null());
        all.extend(set.map(|(field, direction)| EntityOrder { field: field.clone(), descending: direction == "desc" }));
        order = fields.get(THEN).unwrap_or(&Json::Null);
    }

    all
}
