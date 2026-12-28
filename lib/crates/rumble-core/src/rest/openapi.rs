//! The OpenAPI 3 description of the REST routes.

use async_graphql::parser::types::OperationType;
use async_graphql::registry::{MetaType, MetaTypeName, Registry};
use serde_json::{Map, Value as Json, json};

use super::RestConfig;
use super::routes::Route;
use super::schema::{named_schemas, output_schema, type_schema};
use super::view::{Keys, View};
use crate::Engine;
use crate::types::TypedName;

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
            add_path(&mut paths, format!("{base}{}", r.template()), docs);
        }

        let mut schemas = named_schemas(view, used);
        let webhooks = config.webhooks.is_some() && self.has_subscriptions();
        if webhooks {
            webhook_paths(base, &mut paths);
            webhook_schemas(&self.api.routes, &mut schemas);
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

/// Adds the methods of a path, which may have others: a query and a mutation of
/// one name share theirs, and a table may be called `webhook`.
fn add_path(paths: &mut Map<String, Json>, path: String, methods: Json) {
    match (paths.entry(path).or_insert_with(|| json!({})), methods) {
        (Json::Object(known), Json::Object(methods)) => known.extend(methods),
        (known, methods) => *known = methods,
    }
}

/// The arguments of a route, where a request has them.
#[derive(Default)]
struct Arguments {
    path: Vec<Json>,

    /// Those of a `GET` besides the path.
    query: Vec<Json>,

    /// The same in the body of every other method; `None` without any.
    body: Option<Json>,
}

impl Arguments {
    fn of(view: View<'_>, r: &Route, used: &mut Vec<String>) -> Self {
        let mut arguments = Self::default();
        let mut properties = Map::new();
        let mut required = Vec::new();
        for TypedName { name, ty, .. } in &r.args {
            let schema = type_schema(view, ty, used);
            if r.path_args.contains(name) {
                arguments.path.push(json!({ "name": name, "in": "path", "required": true, "schema": schema }));
                continue;
            }

            let mut parameter = json!({ "name": name, "in": "query", "required": ty.ends_with('!') });
            if is_json(view, ty) {
                parameter["content"] = json!({ "application/json": { "schema": schema } });
            } else {
                parameter["schema"] = schema.clone();
            }

            arguments.query.push(parameter);
            properties.insert(name.clone(), schema);
            required.extend(ty.ends_with('!').then_some(name));
        }

        if !properties.is_empty() {
            let schema = json!({ "type": "object", "properties": properties, "required": required });
            arguments.body = Some(json!({
                "required": !required.is_empty(),
                "content": { "application/json": { "schema": schema } },
            }));
        }

        arguments
    }
}

/// Whether a query string has an argument of this type as JSON.
fn is_json(view: View<'_>, ty: &str) -> bool {
    let name = MetaTypeName::concrete_typename(ty);
    MetaTypeName::create(ty).unwrap_non_null().is_list()
        || matches!(view.registry.types.get(name), Some(MetaType::InputObject { .. }))
        || view.scalars.get(name).is_some_and(|s| s["type"] == "object" || s["type"] == "array")
}

/// The OpenAPI path item of a route: the mutation's method, or QUERY with
/// a body and GET with query parameters.
fn route_docs(view: View<'_>, r: &Route, tag: String, used: &mut Vec<String>) -> Json {
    let Arguments { path, query, body } = Arguments::of(view, r, used);
    let output = output_schema(view, &r.ty, view.top(), used);
    let errors = json!({ "type": "object", "properties": {
        "errors": { "type": "array", "items": { "type": "object" } } } });

    let operation = |id: String, parameters: Vec<Json>, body: Option<Json>| {
        let mut docs = json!({
            "operationId": id,
            "tags": [tag],
            "parameters": parameters,
            "responses": {
                "200": { "description": "", "content": { "application/json": { "schema": output } } },
                "default": { "description": "GraphQL errors", "content": { "application/json": { "schema": errors } } }
            }
        });

        if let Some(description) = &r.description {
            docs["description"] = json!(description);
        }

        if let Some(body) = body {
            docs["requestBody"] = body;
        }

        docs
    };

    if r.kind == OperationType::Mutation {
        return json!({ (r.method.to_ascii_lowercase()): operation(r.name.clone(), path, body) });
    }

    let all = [path.clone(), query].concat();
    json!({
        "query": operation(r.field.clone(), path, body),
        "get": operation(format!("{}_get", r.field), all, None),
    })
}

/// The routes that start, restart and stop a webhook.
fn webhook_paths(base: &str, paths: &mut Map<String, Json>) {
    let id = json!({ "name": "id", "in": "path", "required": true, "schema": { "type": "string" } });
    let schema =
        |name: &str| json!({ "application/json": { "schema": { "$ref": format!("#/components/schemas/{name}") } } });

    let answer = json!({ "200": { "description": "The subscription", "content": schema("WebhookDetailResponse") } });
    let create = json!({ "post": {
        "operationId": "webhook_create",
        "tags": [WEBHOOKS],
        "description": "Starts a subscription; every event is POSTed to `url` as a GraphQL result.",
        "requestBody": { "required": true, "content": schema("WebhookCreateBody") },
        "responses": answer,
    } });

    let change = json!({
        "post": {
            "operationId": "webhook_update",
            "tags": [WEBHOOKS],
            "description": "Restarts a subscription with new variables.",
            "parameters": [id],
            "requestBody": { "required": true, "content": schema("WebhookUpdateBody") },
            "responses": answer,
        },
        "delete": {
            "operationId": "webhook_delete",
            "tags": [WEBHOOKS],
            "description": "Stops a subscription.",
            "parameters": [id],
            "responses": answer,
        },
    });

    add_path(paths, format!("{base}/webhook"), create);
    add_path(paths, format!("{base}/webhook/{{id}}"), change);
}

/// The bodies of these routes.
fn webhook_schemas(routes: &[Route], schemas: &mut Map<String, Json>) {
    let subscriptions: Vec<&str> =
        routes.iter().filter(|r| r.kind == OperationType::Subscription).map(|r| r.field.as_str()).collect();

    let variables = json!({ "type": "object", "description": "The subscription's arguments." });
    let create = json!({
        "type": "object",
        "required": ["subscription", "url"],
        "properties": {
            "subscription": { "type": "string", "enum": subscriptions, "description": "The subscription field." },
            "variables": variables,
            "url": { "type": "string", "format": "uri", "description": "Where events are POSTed." },
        },
    });

    let detail = json!({
        "type": "object",
        "properties": { "id": { "type": "string", "description": "Use it to update or stop the subscription." } },
    });

    schemas.insert("WebhookCreateBody".into(), create);
    schemas.insert("WebhookUpdateBody".into(), json!({ "type": "object", "properties": { "variables": variables } }));
    schemas.insert("WebhookDetailResponse".into(), detail);
}

/// The entity a route serves, to group the docs by: the object type it
/// returns, or for scalar results (counts, custom fields) the type of a
/// query its name starts with (`postsCount` -> `Post`).
fn entity(registry: &Registry, routes: &[Route], route: &Route) -> String {
    let object = |ty: &str| {
        matches!(registry.types.get(MetaTypeName::concrete_typename(ty)), Some(MetaType::Object { .. }))
            .then(|| MetaTypeName::concrete_typename(ty).to_owned())
    };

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
