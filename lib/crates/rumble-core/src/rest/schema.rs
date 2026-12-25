//! JSON Schemas of the API's types, for the OpenAPI description and the
//! arguments of MCP tools.

use async_graphql::registry::{MetaInputValue, MetaType, Registry};
use serde_json::{Map, Value as Json, json};

use super::routes::{Hide, Keys, Shape, named, shape};

/// The schemas of the types that `used` names, and of those they refer to,
/// without what `hide` names.
pub(crate) fn named_schemas(registry: &Registry, mut used: Vec<String>, hide: &Hide) -> Map<String, Json> {
    let mut schemas = Map::new();
    let mut next = 0;
    // describing a type adds the types of its fields
    while let Some(name) = used.get(next).cloned() {
        next += 1;

        if let Some(schema) = named_schema(registry, &name, &mut used, hide) {
            schemas.insert(name, schema);
        }
    }

    schemas
}

/// The type of a list's items (`[User!]!` is `User!`).
fn list_item(ty: &str) -> Option<&str> {
    ty.trim_end_matches('!').strip_prefix('[')?.strip_suffix(']')
}

fn scalar_schema(name: &str) -> Option<Json> {
    Some(match name {
        "Int" => json!({ "type": "integer" }),
        "Float" => json!({ "type": "number" }),
        "Boolean" => json!({ "type": "boolean" }),
        "String" | "ID" => json!({ "type": "string" }),
        "DateTime" => json!({ "type": "string", "format": "date-time" }),
        "Date" => json!({ "type": "string", "format": "date" }),
        "BigInt" => json!({ "type": "integer", "format": "int64" }),
        "JSON" => json!({}),
        _ => return None,
    })
}

/// The schema of an input type reference; input objects and enums become
/// components.
pub(crate) fn type_schema(registry: &Registry, ty: &str, used: &mut Vec<String>) -> Json {
    if let Some(inner) = list_item(ty) {
        return json!({ "type": "array", "items": type_schema(registry, inner, used) });
    }

    let name = named(ty);
    if let Some(s) = scalar_schema(name) {
        return s;
    }

    match registry.types.get(name) {
        Some(MetaType::InputObject { .. } | MetaType::Enum { .. }) => {
            if !used.iter().any(|u| u == name) {
                used.push(name.to_string());
            }

            json!({ "$ref": format!("#/components/schemas/{name}") })
        }
        // host scalars
        _ => json!({ "type": "string" }),
    }
}

fn named_schema(registry: &Registry, name: &str, used: &mut Vec<String>, hide: &Hide) -> Option<Json> {
    match registry.types.get(name)? {
        MetaType::Enum { enum_values, description, .. } => Some(json!({
            "type": "string",
            "enum": enum_values.keys().filter(|value| !hide.member(name, value)).collect::<Vec<_>>(),
            "description": description,
        })),
        MetaType::InputObject { input_fields, description, .. } => {
            let mut props = Map::new();
            let mut required = Vec::new();
            for f in input_fields.values().filter(|f| !hide.field(name, &f.name, &f.ty)) {
                props.insert(f.name.clone(), input_field_schema(registry, f, used));

                if f.ty.ends_with('!') {
                    required.push(f.name.clone());
                }
            }

            let mut s = json!({ "type": "object", "properties": props, "description": description });
            if !required.is_empty() {
                s["required"] = json!(required);
            }

            Some(s)
        }
        _ => None,
    }
}

fn input_field_schema(registry: &Registry, f: &MetaInputValue, used: &mut Vec<String>) -> Json {
    let mut s = type_schema(registry, &f.ty, used);
    if let (Some(d), Json::Object(m)) = (&f.description, &mut s)
        && !m.contains_key("$ref")
    {
        m.insert("description".into(), Json::String(d.clone()));
    }

    s
}

/// The schema of a route's response: the fields [`selection`] picks.
pub(crate) fn output_schema(
    registry: &Registry,
    keys: &Keys,
    ty: &str,
    depth: usize,
    relations: usize,
    used: &mut Vec<String>,
    hide: &Hide,
) -> Json {
    if let Some(inner) = list_item(ty) {
        return json!({ "type": "array", "items": output_schema(registry, keys, inner, depth, relations, used, hide) });
    }

    let Some(MetaType::Object { fields, description, .. }) = registry.types.get(named(ty)) else {
        return type_schema(registry, ty, used);
    };

    let mut props = Map::new();
    for f in fields.values().filter(|f| !hide.field(named(ty), &f.name, &f.ty)) {
        let schema = match shape(registry, keys, f, depth, relations) {
            Shape::Leaf => type_schema(registry, &f.ty, used),
            Shape::Keys(key) => {
                let Some(MetaType::Object { fields: target, .. }) = registry.types.get(named(&f.ty)) else { continue };
                let mut item = Map::new();
                for k in key {
                    if let Some(kf) = target.get(k.as_str()) {
                        item.insert(k.clone(), type_schema(registry, &kf.ty, used));
                    }
                }

                let item = json!({ "type": "object", "properties": item });
                if f.ty.starts_with('[') { json!({ "type": "array", "items": item }) } else { item }
            }
            Shape::Expand => {
                let relations = if keys.contains_key(named(&f.ty)) { relations - 1 } else { relations };
                output_schema(registry, keys, &f.ty, depth + 1, relations, used, hide)
            }
            Shape::Skip => continue,
        };

        props.insert(f.name.clone(), schema);
    }

    json!({ "type": "object", "properties": props, "description": description })
}
