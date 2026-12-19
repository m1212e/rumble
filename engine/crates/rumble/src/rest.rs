//! REST endpoints derived from the GraphQL schema, in the style of SOFA.
//!
//! Every root field is a route named after it under the base path:
//!
//! - Queries answer `QUERY` (RFC 9110 extension, arguments as a JSON body)
//!   and `GET` (arguments in the query string, JSON for input objects and
//!   lists): `QUERY /api/users`, `GET /api/user/{id}`. Required `ID!`
//!   arguments are path segments.
//! - Mutations answer `POST`, or the HTTP verb their name starts with:
//!   `deleteBook(id: ID!)` is `DELETE /api/deleteBook/{id}`, `putBook` is
//!   `PUT`, and so on for `patch` and `post`. Arguments come as a JSON body;
//!   required `ID!` arguments are path segments except for `POST`.
//! - Subscriptions are delivered to webhooks (see [`crate::webhook`]).
//!
//! A route answers with the field's value. Objects carry their scalar
//! fields and embedded objects; related rows come as their primary key
//! (`"author": { "id": "a1" }`, `"books": [{ "id": "b1" }]`), as SOFA does.
//! [`RestConfig::relation_depth`] expands that many levels of relations in
//! full first. `GET {base}/openapi.json` describes all routes.

use async_graphql::registry::{MetaInputValue, MetaType, Registry};
use serde_json::{json, Map, Value as Json};

use crate::http::{query_params, HttpRequest, HttpResponse};
use crate::{Error, Rumble};

/// REST routes next to GraphQL, one per root field.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
#[serde(rename_all = "camelCase", default)]
pub struct RestConfig {
    /// Where the routes live (default `/api`).
    pub base_path: String,
    /// How many levels of relations are returned in full before related
    /// rows come as their primary key only. `0` (the default, as in SOFA):
    /// `{ "id": "b1", "author": { "id": "a1" } }`; `1`: the author in full,
    /// with its own relations as keys.
    pub relation_depth: usize,
    /// Subscriptions delivered to webhooks (`{base}/webhook`).
    #[serde(skip)]
    pub webhooks: Option<crate::webhook::WebhookConfig>,
}

impl Default for RestConfig {
    fn default() -> Self {
        Self { base_path: "/api".into(), relation_depth: 0, webhooks: None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Query,
    Mutation,
    /// Not a route: served through webhooks.
    Subscription,
}

#[derive(Clone, Debug)]
pub(crate) struct Route {
    pub(crate) kind: Kind,
    pub(crate) field: String,
    pub(crate) description: Option<String>,
    /// Path segments after the field name, by argument name.
    path_args: Vec<String>,
    pub(crate) args: Vec<(String, String)>,
    pub(crate) ty: String,
    /// The HTTP method of a mutation.
    method: &'static str,
}

impl Route {
    /// The GraphQL operation for this route with the given variables.
    pub(crate) fn operation(&self, registry: &Registry, keys: &Keys, config: &RestConfig, variables: &Map<String, Json>) -> String {
        self.operation_hiding(registry, keys, config.relation_depth, variables, &Hide::default())
    }

    /// The operation, leaving out what `hide` names.
    pub(crate) fn operation_hiding(
        &self,
        registry: &Registry,
        keys: &Keys,
        relation_depth: usize,
        variables: &Map<String, Json>,
        hide: &Hide,
    ) -> String {
        // required arguments are always passed, so a missing one is reported
        let given: Vec<&(String, String)> =
            self.args.iter().filter(|(n, t)| variables.contains_key(n) || t.ends_with('!')).collect();
        let decls: Vec<String> = given.iter().map(|(n, t)| format!("${n}: {t}")).collect();
        let pass: Vec<String> = given.iter().map(|(n, _)| format!("{n}: ${n}")).collect();
        format!(
            "{} {}{{ {}{} {} }}",
            match self.kind {
                Kind::Query => "query",
                Kind::Mutation => "mutation",
                Kind::Subscription => "subscription",
            },
            if decls.is_empty() { String::new() } else { format!("({}) ", decls.join(", ")) },
            self.field,
            if pass.is_empty() { String::new() } else { format!("({})", pass.join(", ")) },
            selection(registry, keys, &self.ty, 0, relation_depth, hide),
        )
    }
}

/// Fields left out of generated selections: those of hidden types, and
/// single fields by `(type, field)`. Used for AI callers.
#[derive(Default, Debug)]
pub(crate) struct Hide {
    pub(crate) types: std::collections::HashSet<String>,
    pub(crate) fields: std::collections::HashSet<(String, String)>,
}

impl Hide {
    pub(crate) fn field(&self, parent: &str, f: &async_graphql::registry::MetaField) -> bool {
        self.types.contains(named(&f.ty)) || self.fields.contains(&(parent.to_string(), f.name.clone()))
    }
}

/// The named type of a type reference like `[User!]!`.
pub(crate) fn named(ty: &str) -> &str {
    ty.trim_matches(|c| c == '[' || c == ']' || c == '!')
}

/// Primary key fields per object type: the arguments of its single query.
pub(crate) type Keys = std::collections::HashMap<String, Vec<String>>;

pub(crate) fn keys(registry: &Registry) -> Keys {
    let mut keys = Keys::new();
    if let Some(MetaType::Object { fields, .. }) = registry.types.get(registry.query_type.as_str()) {
        for f in fields.values() {
            if f.ty.ends_with('!') && !f.ty.starts_with('[') && !f.args.is_empty() && f.args.values().all(|a| a.ty == "ID!") {
                keys.entry(named(&f.ty).to_string())
                    .or_insert_with(|| f.args.keys().map(|k| k.to_string()).collect());
            }
        }
    }
    keys
}

/// How a route shows a field of an object type.
enum Shape<'a> {
    Leaf,
    /// An embedded object, or a relation still within the relation depth.
    Expand,
    /// A relation past the relation depth: the related rows' keys.
    Keys(&'a [String]),
    Skip,
}

fn shape<'a>(registry: &Registry, keys: &'a Keys, f: &async_graphql::registry::MetaField, depth: usize, relations: usize) -> Shape<'a> {
    if f.name.starts_with("__") || f.args.values().any(|a| a.ty.ends_with('!')) {
        return Shape::Skip;
    }
    match registry.types.get(named(&f.ty)) {
        Some(MetaType::Scalar { .. } | MetaType::Enum { .. }) => Shape::Leaf,
        Some(MetaType::Object { .. }) => match keys.get(named(&f.ty)) {
            Some(_) if relations > 0 => Shape::Expand,
            Some(key) => Shape::Keys(key),
            None if f.args.is_empty() && depth < 3 => Shape::Expand,
            None => Shape::Skip,
        },
        _ => Shape::Skip,
    }
}

/// What a route selects of a type (see the module docs).
fn selection(registry: &Registry, keys: &Keys, ty: &str, depth: usize, relations: usize, hide: &Hide) -> String {
    let Some(MetaType::Object { fields, .. }) = registry.types.get(named(ty)) else {
        return String::new();
    };
    let mut out = Vec::new();
    for f in fields.values().filter(|f| !hide.field(named(ty), f)) {
        match shape(registry, keys, f, depth, relations) {
            Shape::Leaf => out.push(f.name.clone()),
            Shape::Keys(key) => out.push(format!("{} {{ {} }}", f.name, key.join(" "))),
            Shape::Expand => {
                let relations = if keys.contains_key(named(&f.ty)) { relations - 1 } else { relations };
                let inner = selection(registry, keys, &f.ty, depth + 1, relations, hide);
                if !inner.is_empty() {
                    out.push(format!("{} {inner}", f.name));
                }
            }
            Shape::Skip => {}
        }
    }
    if out.is_empty() {
        String::new()
    } else {
        format!("{{ {} }}", out.join(" "))
    }
}

/// The HTTP method a mutation's name asks for, `POST` otherwise.
fn mutation_method(name: &str) -> &'static str {
    for (prefix, method) in [("post", "POST"), ("put", "PUT"), ("patch", "PATCH"), ("delete", "DELETE")] {
        if let Some(rest) = name.strip_prefix(prefix) {
            if rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_uppercase() || c == '_') {
                return method;
            }
        }
    }
    "POST"
}

pub(crate) fn routes(registry: &Registry) -> Vec<Route> {
    let mut routes = Vec::new();
    let roots = [(registry.query_type.as_str(), Kind::Query)]
        .into_iter()
        .chain(registry.mutation_type.as_deref().map(|m| (m, Kind::Mutation)))
        .chain(registry.subscription_type.as_deref().map(|s| (s, Kind::Subscription)));
    for (root, kind) in roots {
        let mutation = kind == Kind::Mutation;
        let Some(MetaType::Object { fields, .. }) = registry.types.get(root) else {
            continue;
        };
        for f in fields.values() {
            if f.name.starts_with("__") {
                continue;
            }
            let method = if mutation { mutation_method(&f.name) } else { "QUERY" };
            // required ids are path segments, except for POST (creating)
            let path_args = if method == "POST" {
                vec![]
            } else {
                f.args.values().filter(|a| a.ty == "ID!").map(|a| a.name.clone()).collect()
            };
            routes.push(Route {
                kind,
                field: f.name.clone(),
                description: f.description.clone(),
                path_args,
                args: f.args.values().map(|a| (a.name.clone(), a.ty.clone())).collect(),
                ty: f.ty.clone(),
                method,
            });
        }
    }
    routes
}

/// The part of `url`'s path below the base path, if it is under it.
pub(crate) fn rest_path<'u>(config: &RestConfig, url: &'u str) -> Option<&'u str> {
    let path = url.split(['?', '#']).next().unwrap_or("");
    // full URLs: drop scheme and host
    let path = match path.find("://") {
        Some(i) => path[i + 3..].find('/').map(|j| &path[i + 3 + j..]).unwrap_or("/"),
        None => path,
    };
    let rest = path.strip_prefix(config.base_path.trim_end_matches('/'))?;
    (rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

/// Reads a query string argument as the GraphQL type `ty` expects.
fn arg_value(registry: &Registry, ty: &str, raw: &str) -> Result<Json, String> {
    let list = ty.starts_with('[');
    let parse_json = || serde_json::from_str::<Json>(raw).map_err(|e| format!("not valid JSON: {e}"));
    if list {
        return parse_json();
    }
    match (named(ty), registry.types.get(named(ty))) {
        ("Int", _) => raw.parse::<i64>().map(Json::from).map_err(|_| "not an integer".into()),
        ("Float", _) => raw.parse::<f64>().map(Json::from).map_err(|_| "not a number".into()),
        ("Boolean", _) => raw.parse::<bool>().map(Json::from).map_err(|_| "not true or false".into()),
        ("JSON", _) | (_, Some(MetaType::InputObject { .. })) => parse_json(),
        _ => Ok(Json::String(raw.to_string())),
    }
}

pub(crate) fn status_of(errors: &[async_graphql::ServerError]) -> u16 {
    let code = |e: &async_graphql::ServerError| {
        e.extensions
            .as_ref()
            .and_then(|x| x.get("code"))
            .and_then(|c| match c {
                async_graphql::Value::String(s) => Some(s.clone()),
                _ => None,
            })
    };
    errors
        .iter()
        .map(|e| Error::status_of_code(code(e).as_deref()).unwrap_or(400))
        .max()
        .unwrap_or(400)
}

pub(crate) fn json_response(status: u16, body: &Json) -> HttpResponse {
    HttpResponse::new(status, "application/json; charset=utf-8", body.to_string())
}

impl Rumble {
    /// Answers a request for a path under `config.base_path`.
    pub(crate) async fn rest(
        &self,
        config: &RestConfig,
        request: &HttpRequest,
        ctx: impl std::future::Future<Output = Result<crate::Ctx, crate::Error>>,
    ) -> HttpResponse {
        self.rest_inner(config, request, ctx).await.unwrap_or_else(|| {
            json_response(404, &json!({ "errors": [{ "message": "no such route" }] }))
        })
    }

    async fn rest_inner(
        &self,
        config: &RestConfig,
        request: &HttpRequest,
        ctx: impl std::future::Future<Output = Result<crate::Ctx, crate::Error>>,
    ) -> Option<HttpResponse> {
        let rest = rest_path(config, &request.url)?;
        let segments: Vec<String> = rest
            .split('/')
            .filter(|s| !s.is_empty())
            .map(crate::http::decode)
            .collect();
        let method = request.method.to_ascii_uppercase();
        if segments.len() == 1 && segments[0] == "openapi.json" && method == "GET" {
            return Some(json_response(200, &self.openapi_for(config)));
        }
        // the explorer, with the API docs (development by default)
        let wants_html = request.header("accept").is_some_and(|a| a.contains("text/html"));
        if self.http.graphiql && method == "GET" && wants_html && (segments.is_empty() || segments == ["docs"]) {
            let spec = format!("{}/openapi.json", config.base_path.trim_end_matches('/'));
            return Some(HttpResponse::new(200, "text/html; charset=utf-8", explorer_page(&spec)));
        }
        let Some(name) = segments.first() else {
            return Some(json_response(404, &json!({ "errors": [{ "message": "no such route" }] })));
        };
        if segments[0] == "webhook" && self.has_subscriptions() {
            if let Some(webhooks) = &config.webhooks {
                return Some(self.webhook(config, webhooks, &method, &segments[1..], request, ctx).await);
            }
        }
        let Some(route) = self
            .routes
            .iter()
            .find(|r| r.kind != Kind::Subscription && &r.field == name && r.path_args.len() == segments.len() - 1)
        else {
            return Some(json_response(404, &json!({ "errors": [{ "message": format!("no route `{name}`") }] })));
        };
        let allowed: &[&str] = if route.kind == Kind::Mutation { &[route.method] } else { &["QUERY", "GET"] };
        if !allowed.contains(&method.as_str()) {
            let allow = allowed.join(", ");
            let mut res = json_response(405, &json!({ "errors": [{ "message": format!("use {allow}") }] }));
            res.headers.push(("allow".into(), allow));
            return Some(res);
        }

        let registry = self.schema.registry();
        let mut variables = Map::new();
        let unknown = |k: &str| json_response(400, &json!({ "errors": [{ "message": format!("unknown argument `{k}`") }] }));
        for (k, v) in query_params(&request.url) {
            let Some((_, ty)) = route.args.iter().find(|(n, _)| *n == k) else {
                return Some(unknown(&k));
            };
            match arg_value(registry, ty, &v) {
                Ok(value) => {
                    variables.insert(k, value);
                }
                Err(e) => {
                    return Some(json_response(400, &json!({ "errors": [{ "message": format!("argument `{k}`: {e}") }] })));
                }
            }
        }
        if method != "GET" && !request.body.is_empty() {
            match serde_json::from_slice::<Json>(&request.body) {
                Ok(Json::Object(body)) => {
                    if let Some(k) = body.keys().find(|k| !route.args.iter().any(|(n, _)| n == *k)) {
                        return Some(unknown(k));
                    }
                    variables.extend(body)
                }
                _ => {
                    return Some(json_response(400, &json!({ "errors": [{ "message": "send the arguments as a JSON object" }] })));
                }
            }
        }
        for (name, value) in route.path_args.iter().zip(&segments[1..]) {
            variables.insert(name.clone(), Json::String(value.clone()));
        }
        let query = route.operation(registry, &self.keys, config, &variables);
        let ctx = match ctx.await {
            Ok(c) => c,
            Err(e) => return Some(self.context_failed(&e)),
        };
        let gql = async_graphql::Request::new(query).variables(async_graphql::Variables::from_json(Json::Object(variables)));
        let response = self.execute(self.session_via(ctx, "rest"), gql).await;
        if !response.errors.is_empty() {
            let status = status_of(&response.errors);
            return Some(json_response(status, &json!({ "errors": response.errors })));
        }
        let data = response.data.into_json().unwrap_or(Json::Null);
        Some(json_response(200, data.get(&route.field).unwrap_or(&Json::Null)))
    }

    /// An OpenAPI 3 description of the REST routes.
    pub fn openapi(&self) -> Json {
        let config = self.http_config().rest.clone().unwrap_or_default();
        self.openapi_for(&config)
    }

    fn openapi_for(&self, config: &RestConfig) -> Json {
        let registry = self.schema.registry();
        let base = config.base_path.trim_end_matches('/');
        let mut paths = Map::new();
        let mut used = Vec::new();
        for r in self.routes.iter().filter(|r| r.kind != Kind::Subscription) {
            let mutation = r.kind == Kind::Mutation;
            let mut path = format!("{base}/{}", r.field);
            for p in &r.path_args {
                path.push_str(&format!("/{{{p}}}"));
            }
            let mut path_params = Vec::new();
            let mut query_params = Vec::new();
            let mut body = Map::new();
            let mut required = Vec::new();
            for (name, ty) in &r.args {
                let schema = type_schema(registry, ty, &mut used);
                if r.path_args.contains(name) {
                    path_params.push(json!({ "name": name, "in": "path", "required": true, "schema": schema }));
                    continue;
                }
                let complex = ty.starts_with('[')
                    || matches!(registry.types.get(named(ty)), Some(MetaType::InputObject { .. }));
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
            let output = output_schema(registry, &self.keys, &r.ty, 0, config.relation_depth, &mut used, &Hide::default());
            let tag = entity(registry, &self.routes, r);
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
            if mutation {
                item.insert(r.method.to_ascii_lowercase(), op(r.field.clone(), path_params.clone(), true));
            } else {
                item.insert("query".into(), op(r.field.clone(), path_params.clone(), true));
                let mut get_params = path_params.clone();
                get_params.extend(query_params);
                item.insert("get".into(), op(format!("{}_get", r.field), get_params, false));
            }
            paths.insert(path, Json::Object(item));
        }
        let mut schemas = Map::new();
        let mut i = 0;
        while i < used.len() {
            let name = used[i].clone();
            if let Some(s) = named_schema(registry, &name, &mut used) {
                schemas.insert(name, s);
            }
            i += 1;
        }
        if config.webhooks.is_some() && self.has_subscriptions() {
            webhook_docs(&self.routes, base, &mut paths, &mut schemas);
        }
        json!({
            "openapi": "3.2.0",
            "info": { "title": "rumble API", "version": "1.0.0" },
            "tags": tags(registry, &self.routes, config.webhooks.is_some() && self.has_subscriptions()),
            "paths": paths,
            "components": { "schemas": schemas },
        })
    }
}

fn webhook_docs(routes: &[Route], base: &str, paths: &mut Map<String, Json>, schemas: &mut Map<String, Json>) {
    let subscriptions: Vec<&str> =
        routes.iter().filter(|r| r.kind == Kind::Subscription).map(|r| r.field.as_str()).collect();
    let id = json!({ "name": "id", "in": "path", "required": true, "schema": { "type": "string" } });
    let answer = json!({ "200": { "description": "The subscription", "content": { "application/json": {
        "schema": { "$ref": "#/components/schemas/WebhookDetailResponse" } } } } });
    paths.insert(format!("{base}/webhook"), json!({ "post": {
        "operationId": "webhook_create",
        "tags": [WEBHOOKS],
        "description": "Starts a subscription; every event is POSTed to `url` as a GraphQL result.",
        "requestBody": { "required": true, "content": { "application/json": {
            "schema": { "$ref": "#/components/schemas/WebhookCreateBody" } } } },
        "responses": answer,
    } }));
    paths.insert(format!("{base}/webhook/{{id}}"), json!({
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
    }));
    let variables = json!({ "type": "object", "description": "The subscription's arguments." });
    schemas.insert("WebhookCreateBody".into(), json!({
        "type": "object",
        "required": ["subscription", "url"],
        "properties": {
            "subscription": { "type": "string", "enum": subscriptions, "description": "The subscription field." },
            "variables": variables,
            "url": { "type": "string", "format": "uri", "description": "Where events are POSTed." },
        },
    }));
    schemas.insert("WebhookUpdateBody".into(), json!({ "type": "object", "properties": { "variables": variables } }));
    schemas.insert("WebhookDetailResponse".into(), json!({
        "type": "object",
        "properties": { "id": { "type": "string", "description": "Use it to update or stop the subscription." } },
    }));
}

fn scalar_schema(name: &str) -> Option<Json> {
    Some(match name {
        "Int" => json!({ "type": "integer" }),
        "Float" => json!({ "type": "number" }),
        "Boolean" => json!({ "type": "boolean" }),
        "String" | "ID" => json!({ "type": "string" }),
        "DateTime" => json!({ "type": "string", "format": "date-time" }),
        "Date" => json!({ "type": "string", "format": "date" }),
        "BigInt" => json!({ "type": "string", "format": "int64" }),
        "JSON" => json!({}),
        _ => return None,
    })
}

/// The schema of an input type reference; input objects and enums become
/// components.
pub(crate) fn type_schema(registry: &Registry, ty: &str, used: &mut Vec<String>) -> Json {
    if let Some(inner) = ty.trim_end_matches('!').strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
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

pub(crate) fn named_schema(registry: &Registry, name: &str, used: &mut Vec<String>) -> Option<Json> {
    match registry.types.get(name)? {
        MetaType::Enum { enum_values, description, .. } => Some(json!({
            "type": "string",
            "enum": enum_values.keys().collect::<Vec<_>>(),
            "description": description,
        })),
        MetaType::InputObject { input_fields, description, .. } => {
            let mut props = Map::new();
            let mut required = Vec::new();
            for f in input_fields.values() {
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
    if let (Some(d), Json::Object(m)) = (&f.description, &mut s) {
        if !m.contains_key("$ref") {
            m.insert("description".into(), Json::String(d.clone()));
        }
    }
    s
}

/// The schema of a route's response: the fields [`selection`] picks.
pub(crate) fn output_schema(registry: &Registry, keys: &Keys, ty: &str, depth: usize, relations: usize, used: &mut Vec<String>, hide: &Hide) -> Json {
    if let Some(inner) = ty.trim_end_matches('!').strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        return json!({ "type": "array", "items": output_schema(registry, keys, inner, depth, relations, used, hide) });
    }
    let Some(MetaType::Object { fields, description, .. }) = registry.types.get(named(ty)) else {
        return type_schema(registry, ty, used);
    };
    let mut props = Map::new();
    for f in fields.values().filter(|f| !hide.field(named(ty), f)) {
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

impl Rumble {
    /// The status and message answering a request whose context failed;
    /// internal errors are reported and masked like any other.
    pub(crate) fn context_failure(&self, e: &Error) -> (u16, String) {
        if !e.is_internal() {
            return (e.context_status(), e.message().to_owned());
        }
        if let Some(report) = &self.errors.report {
            report(e);
        }
        let message = if self.errors.mask { "Unexpected error.".to_owned() } else { e.message().to_owned() };
        (e.context_status(), message)
    }

    pub(crate) fn context_failed(&self, e: &Error) -> HttpResponse {
        let (status, message) = self.context_failure(e);
        json_response(status, &json!({ "errors": [{ "message": message, "extensions": { "code": e.code().unwrap_or(if status == 401 { "UNAUTHENTICATED" } else { "INTERNAL_SERVER_ERROR" }) } }] }))
    }
}

const WEBHOOKS: &str = "Webhooks";
const OTHER: &str = "Other";

impl Rumble {
    fn has_subscriptions(&self) -> bool {
        self.routes.iter().any(|r| r.kind == Kind::Subscription)
    }
}

/// The entity a route serves, to group the docs by: the object type it
/// returns, or for scalar results (counts, custom fields) the type of a
/// query its name starts with (`postsCount` -> `Post`).
fn entity(registry: &Registry, routes: &[Route], route: &Route) -> String {
    let object = |ty: &str| matches!(registry.types.get(named(ty)), Some(MetaType::Object { .. })).then(|| named(ty).to_owned());
    if let Some(name) = object(&route.ty) {
        return name;
    }
    routes
        .iter()
        .filter(|r| r.kind == Kind::Query && r.field != route.field && route.field.starts_with(&r.field))
        .max_by_key(|r| r.field.len())
        .and_then(|r| object(&r.ty))
        .unwrap_or_else(|| OTHER.to_owned())
}

/// One tag per entity, described by its type's description.
fn tags(registry: &Registry, routes: &[Route], webhooks: bool) -> Vec<Json> {
    let mut names: Vec<String> =
        routes.iter().filter(|r| r.kind != Kind::Subscription).map(|r| entity(registry, routes, r)).collect();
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

/// The API explorer (Scalar) for the spec at `spec`.
fn explorer_page(spec: &str) -> String {
    let spec = serde_json::to_string(spec).unwrap_or_default();
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>API reference</title>
</head>
<body>
<div id="app"></div>
<script src="https://cdn.jsdelivr.net/npm/@scalar/api-reference"></script>
<script>Scalar.createApiReference("#app", {{ url: {spec} }});</script>
</body>
</html>"##
    )
}
