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
//! - Subscriptions are delivered to webhooks (see [`crate::engine::webhook`]).
//!
//! A route answers with the field's value. Objects carry their scalar
//! fields and embedded objects; related rows come as their primary key
//! (`"author": { "id": "a1" }`, `"books": [{ "id": "b1" }]`), as SOFA does.
//! [`RestConfig::relation_depth`] expands that many levels of relations in
//! full first. What the caller can't read of a row is null, or left out where
//! the column can't be null. `GET {base}/openapi.json` describes all routes with
//! `api_docs`; elsewhere [`Engine::openapi`](crate::engine::Engine::openapi)
//! still has the description.

mod openapi;
mod routes;
mod schema;
mod view;

use async_graphql::ServerError;
use async_graphql::parser::types::OperationType;
use async_graphql::registry::{MetaType, MetaTypeName};
use std::sync::Arc;

use serde_json::{Map, Number, Value as Json, json};

use crate::engine::error::INTERNAL_SERVER_ERROR;
use crate::engine::graphql::code_of;
use crate::engine::http::url::{path, query_params, segments};
use crate::engine::http::{HttpRequest, HttpResponse};
use crate::engine::session::{Refresh, Transport};
use crate::engine::webhook::WebhookConfig;
use crate::engine::{Engine, ErrorCode, Session, ui};

pub(crate) use routes::{Api, Route, routes};
pub(crate) use schema::{named_schemas, type_schema};
pub(crate) use view::{Hide, View, keys};

/// How deep [`Engine::read_list`] goes, as MCP does.
#[cfg(feature = "runtime-schema")]
pub(crate) const READ_DEPTH: usize = 1;

/// REST routes next to GraphQL, one per root field.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "typescript",
    derive(serde::Deserialize, serde::Serialize, tsify::Tsify),
    serde(rename_all = "camelCase", default)
)]
pub struct RestConfig {
    /// Where the routes live (default `/api`).
    pub base_path: String,

    /// How many levels of relations are returned in full before related
    /// rows come as their primary key only. `0` (the default, as in SOFA):
    /// `{ "id": "b1", "author": { "id": "a1" } }`; `1`: the author in full,
    /// with its own relations as keys.
    pub relation_depth: usize,

    /// Subscriptions delivered to webhooks (`{base}/webhook`).
    #[cfg_attr(feature = "typescript", serde(skip))]
    pub webhooks: Option<WebhookConfig>,
}

impl Default for RestConfig {
    fn default() -> Self {
        Self { base_path: "/api".into(), relation_depth: 0, webhooks: None }
    }
}

impl RestConfig {
    /// Where the routes live (default `/api`).
    pub fn base_path(mut self, path: impl Into<String>) -> Self {
        self.base_path = path.into();
        self
    }

    /// Levels of relations returned in full before related rows come as
    /// their primary key only (default 0, as in SOFA).
    pub fn relation_depth(mut self, depth: usize) -> Self {
        self.relation_depth = depth;
        self
    }

    /// Delivers subscriptions to webhooks under `{base_path}/webhook`.
    pub fn webhooks(mut self, webhooks: WebhookConfig) -> Self {
        self.webhooks = Some(webhooks);
        self
    }

    /// The part of `url`'s path below the base path, if it is under it.
    pub(crate) fn path_below<'u>(&self, url: &'u str) -> Option<&'u str> {
        let below = path(url).strip_prefix(self.base_path.trim_end_matches('/'))?;
        (below.is_empty() || below.starts_with('/')).then_some(below)
    }
}

/// A request, and how to build the context of its caller.
pub(crate) struct Incoming<'a> {
    pub(crate) request: &'a HttpRequest,
    pub(crate) context: Refresh,
}

impl Engine {
    /// Answers a request for `path` below the base path.
    pub(crate) async fn rest(&self, config: &RestConfig, path: &str, incoming: Incoming<'_>) -> HttpResponse {
        let request = incoming.request;
        let segments = segments(path);
        if request.is("GET")
            && let Some(docs) = self.rest_docs(config, &segments, request).await
        {
            return docs;
        }

        let Some((name, args)) = segments.split_first() else {
            return HttpResponse::error(404, "no such route");
        };

        let serves = |r: &&Route| r.kind != OperationType::Subscription && r.serves(name, args);
        let routes: Vec<&Route> = self.api.routes.iter().filter(serves).collect();
        let answers = |route: &&&Route| route.methods().iter().any(|method| request.is(method));
        let route = routes.iter().find(answers);

        // a table called `webhooks` is read at the same paths
        let writes = request.is("POST") || request.is("DELETE");
        if let Some(webhooks) = &config.webhooks
            && name == "webhook"
            && self.has_subscriptions()
            && (writes || route.is_none())
        {
            return self.webhook(config, webhooks, args, incoming).await;
        }

        if routes.is_empty() {
            return HttpResponse::error(404, format!("no route `{name}`"));
        }

        // a query and a mutation of one name share a path
        let methods = || routes.iter().flat_map(|route| route.methods().iter().copied());
        match route {
            Some(route) => self.run_route(config, route, args, incoming).await.unwrap_or_else(|refused| refused),
            None => {
                let allow = methods().collect::<Vec<_>>().join(", ");
                HttpResponse::method_not_allowed(format!("use {allow}"), &allow)
            }
        }
    }

    /// What the REST routes show of the schema.
    pub(crate) fn rest_view(&self, config: &RestConfig) -> View<'_> {
        self.view(config.relation_depth, None)
    }

    pub(crate) fn view<'a>(&'a self, relation_depth: usize, hide: Option<&'a Hide>) -> View<'a> {
        View {
            registry: self.schema.registry(),
            scalars: &self.api.scalars,
            keys: &self.api.keys,
            relation_depth,
            hide,
        }
    }

    pub(crate) fn has_subscriptions(&self) -> bool {
        self.api.routes.iter().any(|r| r.kind == OperationType::Subscription)
    }

    /// The description of the routes, which tells as much as introspection and
    /// is served along with it, and the page showing it with the API docs.
    async fn rest_docs(&self, config: &RestConfig, segments: &[String], request: &HttpRequest) -> Option<HttpResponse> {
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        if segments == ["openapi.json"] && self.shared.api_docs {
            return Some(HttpResponse::json(200, &self.openapi_for(config)));
        }

        let assets = self.ui.as_ref().filter(|_| self.shared.api_docs)?;
        match segments.as_slice() {
            [] | ["docs"] if request.accepts("text/html") => Some(HttpResponse::html(ui::explorer(&config.base_path))),
            ["_assets", name] => Some(ui::serve(assets, name).await),
            _ => None,
        }
    }

    /// Runs the root field of a route; an error is the answer to a request
    /// that did not run.
    async fn run_route(
        &self,
        config: &RestConfig,
        route: &Route,
        path_args: &[String],
        incoming: Incoming<'_>,
    ) -> Result<HttpResponse, HttpResponse> {
        let Incoming { request, context } = incoming;
        let view = self.rest_view(config);
        let variables = route_variables(view, route, request, path_args)?;
        let ctx = context().await.map_err(|e| self.context_failed(&e))?;
        let (value, errors) = self.read_route(route, view, variables, self.session_via(ctx, Transport::Rest)).await;
        if !errors.is_empty() {
            return Ok(HttpResponse::json(status_of(&errors), &json!({ "errors": errors })));
        }

        Ok(HttpResponse::json(200, &value))
    }

    /// The rows of the list query `name` with every field, or `None` when there is
    /// no such query.
    #[cfg(feature = "runtime-schema")]
    pub(crate) async fn read_list(
        &self,
        name: &str,
        arguments: Map<String, Json>,
        session: Arc<Session>,
    ) -> Option<Result<Json, crate::engine::Error>> {
        let is_list = |route: &&Route| route.kind == OperationType::Query && route.field == name;
        let route = self.api.routes.iter().find(is_list)?;
        if let Some(unknown) = arguments.keys().find(|name| route.argument(name).is_none()) {
            return Some(Err(crate::engine::Error::bad_request(format!("unknown argument `{unknown}`"))));
        }

        let hidden = session.is_ai().then_some(&self.api.hidden_from_ai);
        let (value, errors) = self.read_route(route, self.view(READ_DEPTH, hidden), arguments, session).await;
        Some(match errors.first() {
            Some(error) if value.is_null() => Err(crate::engine::Error::bad_request(error.message.clone())),
            _ => Ok(value),
        })
    }

    /// Runs the root field of a route: its value, and the errors.
    pub(crate) async fn read_route(
        &self,
        route: &Route,
        view: View<'_>,
        variables: Map<String, Json>,
        session: Arc<Session>,
    ) -> (Json, Vec<ServerError>) {
        let response = self.execute(session, route.request(route.kind, view, variables)).await;
        let mut data = response.data.into_json().unwrap_or(Json::Null);
        let value = data.get_mut(&route.field).map(Json::take).unwrap_or(Json::Null);
        (value, response.errors)
    }
}

/// The status of a failed request: that of its worst error.
fn status_of(errors: &[ServerError]) -> u16 {
    let status = |e: &ServerError| match code_of(e.extensions.as_ref())? {
        INTERNAL_SERVER_ERROR => Some(500),
        code => ErrorCode::from_name(code).map(ErrorCode::status),
    };

    errors.iter().map(|e| status(e).unwrap_or(400)).max().unwrap_or(400)
}

/// The route's arguments from the query string, the JSON body (not on
/// GET) and the path.
fn route_variables(
    view: View<'_>,
    route: &Route,
    request: &HttpRequest,
    path: &[String],
) -> Result<Map<String, Json>, HttpResponse> {
    let unknown = |k: &str| HttpResponse::error(400, format!("unknown argument `{k}`"));
    let mut variables = Map::new();
    for (k, v) in query_params(&request.url) {
        let Some(ty) = route.argument(&k) else {
            return Err(unknown(&k));
        };

        let value = arg_value(view, ty, &v).map_err(|e| HttpResponse::error(400, format!("argument `{k}`: {e}")))?;

        variables.insert(k, value);
    }

    if !request.is("GET") && !request.body.is_empty() {
        let body: Map<String, Json> = request.json()?;
        if let Some(k) = body.keys().find(|k| route.argument(k).is_none()) {
            return Err(unknown(k));
        }

        variables.extend(body);
    }

    for (name, value) in route.path_args.iter().zip(path) {
        variables.insert(name.clone(), Json::String(value.clone()));
    }

    Ok(variables)
}

/// Whether the values with this JSON Schema are all something else than text.
fn is_not_text(schema: &Json) -> bool {
    schema["type"].as_str().is_some_and(|ty| ty != "string")
}

/// Reads a query string argument as the GraphQL type `ty` expects.
fn arg_value(view: View<'_>, ty: &str, raw: &str) -> Result<Json, String> {
    let name = MetaTypeName::concrete_typename(ty);
    let parse_json = || serde_json::from_str::<Json>(raw).map_err(|e| format!("not valid JSON: {e}"));
    if MetaTypeName::create(ty).unwrap_non_null().is_list() {
        return parse_json();
    }

    match (name, view.registry.types.get(name)) {
        ("Int", _) => raw.parse::<i64>().map(Json::from).map_err(|_| "not an integer".into()),
        ("Float", _) => {
            raw.parse().ok().and_then(Number::from_f64).map(Json::Number).ok_or_else(|| "not a number".into())
        }
        ("Boolean", _) => raw.parse::<bool>().map(Json::from).map_err(|_| "not true or false".into()),
        ("JSON", _) | (_, Some(MetaType::InputObject { .. })) => parse_json(),
        // the scalar itself refuses a value that is no JSON
        (name, _) if view.scalars.get(name).is_some_and(is_not_text) => {
            Ok(parse_json().unwrap_or_else(|_| Json::String(raw.to_string())))
        }
        _ => Ok(Json::String(raw.to_string())),
    }
}
