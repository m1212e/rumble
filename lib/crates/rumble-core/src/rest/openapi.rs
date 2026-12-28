//! The OpenAPI 3 description of the REST routes.

use async_graphql::parser::types::OperationType;
use async_graphql::registry::{MetaType, Registry};
use serde_json::{Map, Value as Json, json};

use super::RestConfig;
use super::routes::{Keys, Route, View, named};
use super::schema::{named_schemas, output_schema, type_schema};
use crate::Engine;

/// The tag of the webhook routes.
const WEBHOOKS: &str = "Webhooks";

/// The tag of the routes that serve no single entity.
const OTHER: &str = "Other";

impl Engine {
    /// The primary key fields of every model's object type, e.g. for the cache
    /// of a client.
    pub fn primary_keys(&self) -> &Keys {
        &self.api.keys
    }

    /// An OpenAPI 3 description of the REST routes.
    pub fn openapi(&self) -> Json {
        self.openapi_for(self.http.rest.as_ref().unwrap_or(&RestConfig::default()))
    }

    pub(super) fn openapi_for(&self, config: &RestConfig) -> Json {
        let view = self.rest_view(config);
        let registry = view.registry;
        let base = config.base_path.trim_end_matches('/');
        let mut paths = Map::new();
        let mut used = Vec::new();
        for r in self.api.routes.iter().filter(|r| r.kind != OperationType::Subscription) {
            let tag = entity(registry, &self.api.routes, r);
            let docs = route_docs(view, r, tag, &mut used);
            // a query and a mutation of one name share a path
            let item = paths.entry(format!("{base}{}", r.template())).or_insert_with(|| json!({}));
            if let (Json::Object(item), Json::Object(docs)) = (item, docs) {
                item.extend(docs);
            }
        }

        let mut schemas = named_schemas(view, used);
        let webhooks = config.webhooks.is_some() && self.has_subscriptions();
        if webhooks {
            webhook_docs(&self.api.routes, base, &mut paths, &mut schemas);
        }

        json!({
            "openapi": "3.2.0",
            "info": { "title": "rumble API", "version": "1.0.0" },
            "tags": tags(registry, &self.api.routes, webhooks),
            "paths": paths,
            "components": { "schemas": schemas },
        })
    }
}

/// The OpenAPI path item of a route: the mutation's method, or QUERY with
/// a body and GET with query parameters.
fn route_docs(view: View<'_>, r: &Route, tag: String, used: &mut Vec<String>) -> Json {
    let mut path_params = Vec::new();
    let mut query_params = Vec::new();
    let mut body = Map::new();
    let mut required = Vec::new();
    for (name, ty) in &r.args {
        let schema = type_schema(view, ty, used);
        if r.path_args.contains(name) {
            path_params.push(json!({ "name": name, "in": "path", "required": true, "schema": schema }));
            continue;
        }

        let complex = ty.starts_with('[')
            || matches!(view.registry.types.get(named(ty)), Some(MetaType::InputObject { .. }))
            || view.scalars.get(named(ty)).is_some_and(|s| s["type"] == "object" || s["type"] == "array");

        let mut p = json!({ "name": name, "in": "query", "required": ty.ends_with('!') });
        if complex {
            p["content"] = json!({ "application/json": { "schema": schema.clone() } });
        } else {
            p["schema"] = schema.clone();
        }

        query_params.push(p);
        body.insert(name.clone(), schema);

        if ty.ends_with('!') {
            required.push(Json::String(name.clone()));
        }
    }

    let output = output_schema(view, &r.ty, view.top(), used);
    let op = |id: String, parameters: Vec<Json>, with_body: bool| {
        let mut op = json!({
            "operationId": id,
            "tags": [tag],
            "parameters": parameters,
            "responses": {
                "200": { "description": "", "content": { "application/json": { "schema": output } } },
                "default": { "description": "GraphQL errors", "content": { "application/json": { "schema": { "type": "object", "properties": { "errors": { "type": "array", "items": { "type": "object" } } } } } } }
            }
        });

        if let Some(d) = &r.description {
            op["description"] = Json::String(d.clone());
        }

        if with_body && !body.is_empty() {
            op["requestBody"] = json!({
                "required": !required.is_empty(),
                "content": { "application/json": { "schema": { "type": "object", "properties": body, "required": required } } },
            });
        }

        op
    };

    let mut item = Map::new();
    if r.kind == OperationType::Mutation {
        item.insert(r.method.to_ascii_lowercase(), op(r.name.clone(), path_params, true));
    } else {
        item.insert("query".into(), op(r.field.clone(), path_params.clone(), true));
        path_params.extend(query_params);
        item.insert("get".into(), op(format!("{}_get", r.field), path_params, false));
    }

    Json::Object(item)
}

fn webhook_docs(routes: &[Route], base: &str, paths: &mut Map<String, Json>, schemas: &mut Map<String, Json>) {
    let subscriptions: Vec<&str> =
        routes.iter().filter(|r| r.kind == OperationType::Subscription).map(|r| r.field.as_str()).collect();

    let id = json!({ "name": "id", "in": "path", "required": true, "schema": { "type": "string" } });
    let answer = json!({ "200": { "description": "The subscription", "content": { "application/json": {
        "schema": { "$ref": "#/components/schemas/WebhookDetailResponse" } } } } });

    // a table called `webhooks` may have them, too
    let mut add = |path: String, methods: Json| match (paths.entry(path).or_insert_with(|| json!({})), methods) {
        (Json::Object(known), Json::Object(methods)) => known.extend(methods),
        (known, methods) => *known = methods,
    };

    add(
        format!("{base}/webhook"),
        json!({ "post": {
        "operationId": "webhook_create",
        "tags": [WEBHOOKS],
        "description": "Starts a subscription; every event is POSTed to `url` as a GraphQL result.",
        "requestBody": { "required": true, "content": { "application/json": {
            "schema": { "$ref": "#/components/schemas/WebhookCreateBody" } } } },
        "responses": answer,
    } }),
    );

    add(
        format!("{base}/webhook/{{id}}"),
        json!({
            "post": {
                "operationId": "webhook_update",
                "tags": [WEBHOOKS],
                "description": "Restarts a subscription with new variables.",
                "parameters": [id],
                "requestBody": { "required": true, "content": { "application/json": {
                    "schema": { "$ref": "#/components/schemas/WebhookUpdateBody" } } } },
                "responses": answer,
            },
            "delete": {
                "operationId": "webhook_delete",
                "tags": [WEBHOOKS],
                "description": "Stops a subscription.",
                "parameters": [id],
                "responses": answer,
            },
        }),
    );

    let variables = json!({ "type": "object", "description": "The subscription's arguments." });
    schemas.insert(
        "WebhookCreateBody".into(),
        json!({
            "type": "object",
            "required": ["subscription", "url"],
            "properties": {
                "subscription": { "type": "string", "enum": subscriptions, "description": "The subscription field." },
                "variables": variables,
                "url": { "type": "string", "format": "uri", "description": "Where events are POSTed." },
            },
        }),
    );

    schemas.insert("WebhookUpdateBody".into(), json!({ "type": "object", "properties": { "variables": variables } }));

    schemas.insert(
        "WebhookDetailResponse".into(),
        json!({
            "type": "object",
            "properties": { "id": { "type": "string", "description": "Use it to update or stop the subscription." } },
        }),
    );
}

/// The entity a route serves, to group the docs by: the object type it
/// returns, or for scalar results (counts, custom fields) the type of a
/// query its name starts with (`postsCount` -> `Post`).
fn entity(registry: &Registry, routes: &[Route], route: &Route) -> String {
    let object =
        |ty: &str| matches!(registry.types.get(named(ty)), Some(MetaType::Object { .. })).then(|| named(ty).to_owned());

    if let Some(name) = object(&route.ty) {
        return name;
    }

    routes
        .iter()
        .filter(|r| r.kind == OperationType::Query && r.field != route.field && route.field.starts_with(&r.field))
        .max_by_key(|r| r.field.len())
        .and_then(|r| object(&r.ty))
        .unwrap_or_else(|| OTHER.to_owned())
}

/// One tag per entity, described by its type's description.
fn tags(registry: &Registry, routes: &[Route], webhooks: bool) -> Vec<Json> {
    let mut names: Vec<String> =
        routes.iter().filter(|r| r.kind != OperationType::Subscription).map(|r| entity(registry, routes, r)).collect();

    names.sort();
    names.dedup();
    // the catch-all last
    names.sort_by_key(|n| n == OTHER);

    let mut out: Vec<Json> = names
        .into_iter()
        .map(|name| {
            let description = match registry.types.get(&name) {
                Some(MetaType::Object { description: Some(d), .. }) => Some(d.clone()),
                _ if name == OTHER => Some("Fields that serve no single entity.".to_owned()),
                _ => None,
            };

            let mut tag = json!({ "name": name });
            if let Some(d) = description {
                tag["description"] = Json::String(d);
            }

            tag
        })
        .collect();

    if webhooks {
        out.push(json!({ "name": WEBHOOKS, "description": "Subscriptions delivered to your URL: every event is POSTed there as a GraphQL result." }));
    }

    out
}
