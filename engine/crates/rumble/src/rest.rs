//! REST endpoints derived from the GraphQL schema, in the style of SOFA:
//! every query field is a `GET` route, every mutation field a `POST` route,
//! named after the field (`GET /api/users`, `GET /api/user/{id}`,
//! `POST /api/createPost`). Arguments come from the query string (JSON for
//! input objects and lists) or the JSON body; required `ID!` arguments are
//! path segments. A route answers with the field's value; objects include
//! their scalar fields (relations are left out, use GraphQL for those).
//! `GET {base}/openapi.json` describes all routes.

use async_graphql::registry::{MetaInputValue, MetaType, Registry};
use serde_json::{json, Map, Value as Json};

use crate::http::{query_params, HttpRequest, HttpResponse};
use crate::Rumble;

/// Serves REST routes under `base_path` (e.g. `/api`).
#[derive(Clone, Debug)]
pub struct RestConfig {
    pub base_path: String,
}

impl Default for RestConfig {
    fn default() -> Self {
        Self { base_path: "/api".into() }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Route {
    mutation: bool,
    field: String,
    description: Option<String>,
    /// Path segments after the field name, by argument name.
    path_args: Vec<String>,
    args: Vec<(String, String)>,
    ty: String,
    selection: String,
}

/// The named type of a type reference like `[User!]!`.
fn named(ty: &str) -> &str {
    ty.trim_matches(|c| c == '[' || c == ']' || c == '!')
}

fn selection(registry: &Registry, ty: &str, depth: usize) -> String {
    let Some(MetaType::Object { fields, .. }) = registry.types.get(named(ty)) else {
        return String::new();
    };
    let mut out = Vec::new();
    for f in fields.values() {
        if f.name.starts_with("__") || f.args.values().any(|a| a.ty.ends_with('!')) {
            continue;
        }
        match registry.types.get(named(&f.ty)) {
            Some(MetaType::Object { .. }) => {
                // custom object values; relations (which take arguments) are left out
                if f.args.is_empty() && depth < 3 {
                    let inner = selection(registry, &f.ty, depth + 1);
                    if !inner.is_empty() {
                        out.push(format!("{} {inner}", f.name));
                    }
                }
            }
            Some(MetaType::Scalar { .. } | MetaType::Enum { .. }) => out.push(f.name.clone()),
            _ => {}
        }
    }
    if out.is_empty() {
        String::new()
    } else {
        format!("{{ {} }}", out.join(" "))
    }
}

pub(crate) fn routes(registry: &Registry) -> Vec<Route> {
    let mut routes = Vec::new();
    let roots = [(registry.query_type.as_str(), false)]
        .into_iter()
        .chain(registry.mutation_type.as_deref().map(|m| (m, true)));
    for (root, mutation) in roots {
        let Some(MetaType::Object { fields, .. }) = registry.types.get(root) else {
            continue;
        };
        for f in fields.values() {
            if f.name.starts_with("__") {
                continue;
            }
            let path_args = if mutation {
                vec![]
            } else {
                f.args.values().filter(|a| a.ty == "ID!").map(|a| a.name.clone()).collect()
            };
            routes.push(Route {
                mutation,
                field: f.name.clone(),
                description: f.description.clone(),
                path_args,
                args: f.args.values().map(|a| (a.name.clone(), a.ty.clone())).collect(),
                ty: f.ty.clone(),
                selection: selection(registry, &f.ty, 0),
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

fn status_of(errors: &[async_graphql::ServerError]) -> u16 {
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
        .map(|e| match code(e).as_deref() {
            Some("NOT_FOUND") => 404,
            Some("FORBIDDEN") => 403,
            Some("INTERNAL_SERVER_ERROR") => 500,
            _ => 400,
        })
        .max()
        .unwrap_or(400)
}

fn json_response(status: u16, body: &Json) -> HttpResponse {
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
            return Some(json_response(200, &self.openapi(config)));
        }
        let Some(name) = segments.first() else {
            return Some(json_response(404, &json!({ "errors": [{ "message": "no such route" }] })));
        };
        let Some(route) = self.routes.iter().find(|r| &r.field == name && r.path_args.len() == segments.len() - 1) else {
            return Some(json_response(404, &json!({ "errors": [{ "message": format!("no route `{name}`") }] })));
        };
        let expected = if route.mutation { "POST" } else { "GET" };
        if method != expected {
            let mut res = json_response(405, &json!({ "errors": [{ "message": format!("use {expected}") }] }));
            res.headers.push(("allow".into(), expected.into()));
            return Some(res);
        }

        let registry = self.schema.registry();
        let mut variables = Map::new();
        for (name, value) in route.path_args.iter().zip(&segments[1..]) {
            variables.insert(name.clone(), Json::String(value.clone()));
        }
        if route.mutation {
            if !request.body.is_empty() {
                match serde_json::from_slice::<Json>(&request.body) {
                    Ok(Json::Object(body)) => variables.extend(body),
                    _ => {
                        return Some(json_response(400, &json!({ "errors": [{ "message": "send the arguments as a JSON object" }] })));
                    }
                }
            }
        } else {
            for (k, v) in query_params(&request.url) {
                let Some((_, ty)) = route.args.iter().find(|(n, _)| *n == k) else {
                    return Some(json_response(400, &json!({ "errors": [{ "message": format!("unknown argument `{k}`") }] })));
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
        }
        // required arguments are always passed, so a missing one is reported
        let given: Vec<&(String, String)> =
            route.args.iter().filter(|(n, t)| variables.contains_key(n) || t.ends_with('!')).collect();
        let decls: Vec<String> = given.iter().map(|(n, t)| format!("${n}: {t}")).collect();
        let pass: Vec<String> = given.iter().map(|(n, _)| format!("{n}: ${n}")).collect();
        let query = format!(
            "{} {}{{ {}{} {} }}",
            if route.mutation { "mutation" } else { "query" },
            if decls.is_empty() { String::new() } else { format!("({}) ", decls.join(", ")) },
            route.field,
            if pass.is_empty() { String::new() } else { format!("({})", pass.join(", ")) },
            route.selection,
        );
        let ctx = match ctx.await {
            Ok(c) => c,
            Err(e) => return Some(json_response(500, &json!({ "errors": [{ "message": e.message() }] }))),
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
    pub fn openapi(&self, config: &RestConfig) -> Json {
        let registry = self.schema.registry();
        let base = config.base_path.trim_end_matches('/');
        let mut paths = Map::new();
        let mut used = Vec::new();
        for r in self.routes.iter() {
            let mut path = format!("{base}/{}", r.field);
            for p in &r.path_args {
                path.push_str(&format!("/{{{p}}}"));
            }
            let mut parameters = Vec::new();
            let mut body = Map::new();
            let mut required = Vec::new();
            for (name, ty) in &r.args {
                let schema = type_schema(registry, ty, &mut used);
                if r.mutation {
                    body.insert(name.clone(), schema);
                    if ty.ends_with('!') {
                        required.push(Json::String(name.clone()));
                    }
                } else {
                    let place = if r.path_args.contains(name) { "path" } else { "query" };
                    let complex = ty.starts_with('[')
                        || matches!(registry.types.get(named(ty)), Some(MetaType::InputObject { .. }));
                    let mut p = json!({ "name": name, "in": place, "required": ty.ends_with('!') });
                    if complex {
                        p["content"] = json!({ "application/json": { "schema": schema } });
                    } else {
                        p["schema"] = schema;
                    }
                    parameters.push(p);
                }
            }
            let mut op = json!({
                "operationId": r.field,
                "parameters": parameters,
                "responses": {
                    "200": { "description": "", "content": { "application/json": { "schema": output_schema(registry, &r.ty, 0, &mut used) } } },
                    "default": { "description": "GraphQL errors", "content": { "application/json": { "schema": { "type": "object", "properties": { "errors": { "type": "array", "items": { "type": "object" } } } } } } }
                }
            });
            if let Some(d) = &r.description {
                op["description"] = Json::String(d.clone());
            }
            if r.mutation {
                op["requestBody"] = json!({ "content": { "application/json": { "schema": { "type": "object", "properties": body, "required": required } } } });
            }
            paths.insert(path, json!({ if r.mutation { "post" } else { "get" }: op }));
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
        json!({
            "openapi": "3.0.3",
            "info": { "title": "rumble API", "version": "1.0.0" },
            "paths": paths,
            "components": { "schemas": schemas },
        })
    }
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
fn type_schema(registry: &Registry, ty: &str, used: &mut Vec<String>) -> Json {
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

fn named_schema(registry: &Registry, name: &str, used: &mut Vec<String>) -> Option<Json> {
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
fn output_schema(registry: &Registry, ty: &str, depth: usize, used: &mut Vec<String>) -> Json {
    if let Some(inner) = ty.trim_end_matches('!').strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        return json!({ "type": "array", "items": output_schema(registry, inner, depth, used) });
    }
    let Some(MetaType::Object { fields, description, .. }) = registry.types.get(named(ty)) else {
        return type_schema(registry, ty, used);
    };
    let mut props = Map::new();
    for f in fields.values() {
        if f.name.starts_with("__") || f.args.values().any(|a| a.ty.ends_with('!')) {
            continue;
        }
        match registry.types.get(named(&f.ty)) {
            Some(MetaType::Object { .. }) if f.args.is_empty() && depth < 3 => {
                props.insert(f.name.clone(), output_schema(registry, &f.ty, depth + 1, used));
            }
            Some(MetaType::Scalar { .. } | MetaType::Enum { .. }) => {
                props.insert(f.name.clone(), type_schema(registry, &f.ty, used));
            }
            _ => {}
        }
    }
    json!({ "type": "object", "properties": props, "description": description })
}
