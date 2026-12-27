//! The types of embedded structs and enums: objects to read, inputs to filter
//! and sort by.

use std::collections::BTreeSet;

use async_graphql::dynamic::{InputObject, InputValue, TypeRef};

use super::SchemaConfig;
use super::inputs::{filter_field, order_field, order_name, where_name};
use super::objects::column_type;
use crate::Error;
use crate::meta::{ColumnMeta, EmbeddedShape, EnumMeta, Meta, ScalarKind};
use crate::types::{EnumType, ObjectType, TypedName, Types};

/// The embedded types the exposed models use, by their index in
/// [`Meta::embedded`].
pub(super) fn embedded_types(meta: &Meta, config: &SchemaConfig) -> Vec<usize> {
    let embedded = |c: &ColumnMeta| match c.kind {
        ScalarKind::Embedded(i) => Some(i),
        _ => None,
    };

    let columns = config.objects.iter().flat_map(|object| &meta.model(object.model).columns);
    let mut found: Vec<usize> = Vec::new();
    let mut open: Vec<usize> = columns.filter_map(embedded).collect();
    while let Some(i) = open.pop() {
        if !found.contains(&i) {
            found.push(i);
            open.extend(meta.embedded[i].columns().into_iter().filter_map(embedded));
        }
    }

    found
}

/// The embedded enums the exposed models use, as GraphQL enums.
fn enum_types(meta: &Meta, config: &SchemaConfig) -> Vec<EnumType> {
    let columns = config.objects.iter().flat_map(|object| &meta.model(object.model).columns);
    let nested = embedded_types(meta, config).into_iter().flat_map(|i| meta.embedded[i].columns());
    let enums: BTreeSet<usize> = columns
        .chain(nested)
        .filter_map(|c| match c.kind {
            ScalarKind::Enum(i) if !meta.enums[i].stored.is_empty() => Some(i),
            _ => None,
        })
        .collect();

    let enum_type = |e: &EnumMeta| EnumType { name: e.name.clone(), description: None, values: e.values.clone() };
    enums.into_iter().map(|i| enum_type(&meta.enums[i])).collect()
}

/// The host's types with the embedded ones.
pub(super) fn with_embedded_types(meta: &Meta, config: &SchemaConfig) -> Result<Types, Error> {
    let mut types = config.types.clone();
    for e in enum_types(meta, config) {
        // the same enum may also be the type of an argument
        if types.enums.get(&e.name).is_some_and(|own| own.values == e.values) {
            continue;
        }

        check_free(&e.name, &types, config)?;
        types.enums.insert(e.name.clone(), e);
    }

    for object in embedded_types(meta, config).into_iter().flat_map(|i| object_types(meta, i)) {
        check_free(&object.name, &types, config)?;
        types.objects.insert(object.name.clone(), object);
    }

    Ok(types)
}

/// An error if another type is called `name`.
fn check_free(name: &str, types: &Types, config: &SchemaConfig) -> Result<(), Error> {
    if types.has(name) || config.objects.iter().any(|o| o.type_name == name) {
        return Err(Error::new(format!(
            "the embedded type `{name}` has the GraphQL name of another type; rename one of them"
        )));
    }

    Ok(())
}

fn object_types(meta: &Meta, index: usize) -> Vec<ObjectType> {
    let field = |c: &ColumnMeta| TypedName::new(&c.name, column_type(meta, c).to_string());
    let object = |name: &str, fields| ObjectType { name: name.to_owned(), description: None, fields };
    let embedded = &meta.embedded[index];

    match &embedded.shape {
        EmbeddedShape::Struct(fields) => vec![object(&embedded.name, fields.iter().map(field).collect())],
        EmbeddedShape::Enum { variant, variants } => {
            let data = variants.iter().map(|v| TypedName::new(&v.name, &v.type_name));
            let whole = object(&embedded.name, std::iter::once(field(variant)).chain(data).collect());
            let parts = variants.iter().map(|v| object(&v.type_name, v.fields.iter().map(field).collect()));
            std::iter::once(whole).chain(parts).collect()
        }
    }
}

/// The filter of every embedded type, and the order of every struct.
pub(super) fn inputs(meta: &Meta, config: &SchemaConfig) -> Vec<InputObject> {
    let mut inputs = Vec::new();
    for i in embedded_types(meta, config) {
        let embedded = &meta.embedded[i];
        let name = where_name(&embedded.name);
        let fields = embedded.filterable().iter().filter_map(|c| filter_field(meta, c));

        inputs.push(
            fields
                .fold(InputObject::new(&name), InputObject::field)
                .field(InputValue::new("isNull", TypeRef::named(TypeRef::BOOLEAN)))
                .field(InputValue::new("isNotNull", TypeRef::named(TypeRef::BOOLEAN)))
                .field(InputValue::new("AND", TypeRef::named_nn_list(&name)))
                .field(InputValue::new("OR", TypeRef::named_nn_list(&name)))
                .field(InputValue::new("NOT", TypeRef::named(&name))),
        );

        if let EmbeddedShape::Struct(fields) = &embedded.shape {
            let order = InputObject::new(order_name(&embedded.name));
            inputs.push(fields.iter().filter_map(|c| order_field(meta, c)).fold(order, InputObject::field));
        }
    }

    inputs
}
