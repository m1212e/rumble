//! JSON Schemas of the API's types, for the OpenAPI description and the
//! arguments of MCP tools.

use async_graphql::registry::{MetaInputValue, MetaType, MetaTypeName};
use serde_json::{Map, Value as Json, json};

use super::view::{Nesting, Shape, View};

/// The schemas of the types that `used` names, and of those they refer to.
pub(crate) fn named_schemas(view: View<'_>, mut used: Vec<String>) -> Map<String, Json> {
    let mut schemas = Map::new();
    let mut next = 0;
    // describing a type adds the types of its fields
    while let Some(name) = used.get(next).cloned() {
        next += 1;

        if let Some(schema) = named_schema(view, &name, &mut used) {
            schemas.insert(name, schema);
        }
    }

    schemas
}

/// The scalars that are described where they are used.
fn scalar_schema(name: &str) -> Option<Json> {
    Some(match name {
        "Int" => json!({ "type": "integer" }),
        "Float" => json!({ "type": "number" }),
        "Boolean" => json!({ "type": "boolean" }),
        "String" | "ID" => json!({ "type": "string" }),
        "DateTime" => json!({ "type": "string", "format": "date-time" }),
        "Date" => json!({ "type": "string", "format": "date" }),
        "JSON" => json!({}),
        _ => return None,
    })
}

/// The schema of an input type reference; input objects, enums and the host's
/// scalars become components.
pub(crate) fn type_schema(view: View<'_>, ty: &str, used: &mut Vec<String>) -> Json {
    if let MetaTypeName::List(inner) = MetaTypeName::create(ty).unwrap_non_null() {
        return json!({ "type": "array", "items": type_schema(view, inner, used) });
    }

    let name = MetaTypeName::concrete_typename(ty);
    if let Some(s) = scalar_schema(name) {
        return s;
    }

    match view.registry.types.get(name) {
        Some(MetaType::InputObject { .. } | MetaType::Enum { .. } | MetaType::Scalar { .. }) => {
            if !used.iter().any(|u| u == name) {
                used.push(name.to_string());
            }

            json!({ "$ref": format!("#/components/schemas/{name}") })
        }
        _ => json!({}),
    }
}

fn named_schema(view: View<'_>, name: &str, used: &mut Vec<String>) -> Option<Json> {
    match view.registry.types.get(name)? {
        MetaType::Scalar { description, .. } => {
            let mut schema = view.scalars.get(name).cloned().unwrap_or_else(|| json!({}));
            if let (Some(description), Json::Object(schema)) = (description, &mut schema) {
                schema.entry("description").or_insert_with(|| json!(description));
            }

            Some(schema)
        }
        MetaType::Enum { enum_values, description, .. } => {
            let values: Vec<_> = enum_values.keys().filter(|value| !view.hides_value(name, value)).collect();
            Some(described(json!({ "type": "string", "enum": values }), description))
        }
        MetaType::InputObject { input_fields, description, .. } => {
            let mut props = Map::new();
            let mut required = Vec::new();
            for f in input_fields.values().filter(|f| !view.hides_field(name, &f.name, &f.ty)) {
                props.insert(f.name.clone(), input_field_schema(view, f, used));

                if f.ty.ends_with('!') {
                    required.push(f.name.clone());
                }
            }

            let mut s = described(json!({ "type": "object", "properties": props }), description);
            if !required.is_empty() {
                s["required"] = json!(required);
            }

            Some(s)
        }
        _ => None,
    }
}

fn input_field_schema(view: View<'_>, f: &MetaInputValue, used: &mut Vec<String>) -> Json {
    let mut s = type_schema(view, &f.ty, used);
    if let (Some(d), Json::Object(m)) = (&f.description, &mut s)
        && !m.contains_key("$ref")
    {
        m.insert("description".into(), Json::String(d.clone()));
    }

    s
}

/// The schema of a route's response: the fields its operation selects.
pub(crate) fn output_schema(view: View<'_>, ty: &str, at: Nesting, used: &mut Vec<String>) -> Json {
    nullable(ty, present_schema(view, ty, at, used))
}

/// `schema` with null, if the type `ty` has it.
fn nullable(ty: &str, mut schema: Json) -> Json {
    // whatever it is
    if ty.ends_with('!') || schema.as_object().is_some_and(Map::is_empty) {
        return schema;
    }

    match schema.get_mut("type") {
        Some(name @ Json::String(_)) => {
            *name = json!([name.take(), "null"]);
            schema
        }
        _ => json!({ "anyOf": [schema, { "type": "null" }] }),
    }
}

/// [`output_schema`] of a value that is there.
fn present_schema(view: View<'_>, ty: &str, at: Nesting, used: &mut Vec<String>) -> Json {
    if let MetaTypeName::List(inner) = MetaTypeName::create(ty).unwrap_non_null() {
        return json!({ "type": "array", "items": output_schema(view, inner, at, used) });
    }

    let Some(MetaType::Object { fields, description, .. }) =
        view.registry.types.get(MetaTypeName::concrete_typename(ty))
    else {
        return type_schema(view, ty, used);
    };

    let mut props = Map::new();
    for f in fields.values().filter(|f| !view.hides_field(MetaTypeName::concrete_typename(ty), &f.name, &f.ty)) {
        let schema = match view.shape(f, at) {
            Shape::Leaf => output_schema(view, &f.ty, at, used),
            Shape::Keys(key) => nullable(&f.ty, key_schema(view, &f.ty, key, used)),
            Shape::Expand(below) => output_schema(view, &f.ty, below, used),
            Shape::Skip => continue,
        };

        props.insert(f.name.clone(), schema);
    }

    described(json!({ "type": "object", "properties": props }), description)
}

/// `schema` with the `description`, which JSON Schema wants to be a text.
fn described(mut schema: Json, description: &Option<String>) -> Json {
    if let Some(description) = description {
        schema["description"] = json!(description);
    }

    schema
}

/// The schema of related rows shown as their keys.
fn key_schema(view: View<'_>, ty: &str, key: &[String], used: &mut Vec<String>) -> Json {
    let mut properties = Map::new();
    if let Some(MetaType::Object { fields, .. }) = view.registry.types.get(MetaTypeName::concrete_typename(ty)) {
        for field in key.iter().filter_map(|name| fields.get(name)) {
            properties.insert(field.name.clone(), type_schema(view, &field.ty, used));
        }
    }

    let row = json!({ "type": "object", "properties": properties });
    if MetaTypeName::create(ty).unwrap_non_null().is_list() { json!({ "type": "array", "items": row }) } else { row }
}
