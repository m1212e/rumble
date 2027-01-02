//! The GraphQL endpoint: requests in a URL or a body, answered whole or as
//! server-sent events.

use async_graphql::parser::types::OperationType;
use async_graphql::{Request, Response, ServerError, Value, Variables};
use futures_util::stream;
use futures_util::{Stream, StreamExt};

use super::message::{HttpRequest, HttpResponse, JSON, is_json};
use super::url::{path, query_params};
use crate::engine::graphql::code_of;
use crate::engine::session::{Refresh, Transport};
use crate::engine::{Engine, ErrorCode, RESPONSE_TOO_LARGE, ui};

impl Engine {
    pub(super) async fn graphql(&self, request: &HttpRequest, context: Refresh) -> HttpResponse {
        if request.is("GET")
            && let Some(page) = self.graphiql(request).await
        {
            return page;
        }

        let mut gql = match document_request(request) {
            Ok(gql) => gql,
            Err(response) => return response,
        };

        let (operation, checked) = self.operation(&mut gql, Transport::GraphQl);
        let kind = operation.map(|operation| operation.kind);
        // GET and QUERY are safe: a link or an image could otherwise run
        // mutations with the user's cookies
        if kind == Some(OperationType::Mutation) && !request.is("POST") {
            return HttpResponse::method_not_allowed("mutations need a POST request", "POST");
        }

        let subscription = kind == Some(OperationType::Subscription);
        if subscription && !request.accepts("text/event-stream") {
            return HttpResponse::error(406, "subscriptions need `accept: text/event-stream` or a WebSocket");
        }

        // the context often asks the database who the caller is
        if let Err(response) = checked {
            return if subscription { sse(stream::iter([response])) } else { graphql_response(request, &response) };
        }

        let ctx = match context().await {
            Ok(c) => c,
            Err(e) => return self.context_failed(&e),
        };

        if subscription {
            return sse(self.execute_stream(self.session_refreshing(ctx, Transport::Sse, context), gql));
        }

        let response = self.execute(self.session_via(ctx, Transport::GraphQl), gql).await;
        graphql_response(request, &response)
    }

    /// GraphiQL for browsers that GET the endpoint without a query, and its files.
    async fn graphiql(&self, request: &HttpRequest) -> Option<HttpResponse> {
        let assets = self.ui.as_ref().filter(|_| self.shared.api_docs)?;
        if let Some(name) = ui::asset_name(&request.url) {
            return Some(ui::serve(assets, name).await);
        }

        let asks = query_params(&request.url).iter().any(|(name, _)| name == "query");
        (!asks && request.accepts("text/html")).then(|| HttpResponse::html(ui::graphiql(path(&request.url))))
    }
}

/// GraphQL over SSE, distinct connections mode.
fn sse(results: impl Stream<Item = Response> + Send + 'static) -> HttpResponse {
    let events = results.map(|response| {
        let data = serde_json::to_string(&response).unwrap_or_default();
        format!("event: next\ndata: {data}\n\n").into_bytes()
    });

    HttpResponse::event_stream(events.chain(stream::once(async { b"event: complete\ndata:\n\n".to_vec() })))
}

/// The GraphQL request in an HTTP request.
pub(crate) fn document_request(request: &HttpRequest) -> Result<Request, HttpResponse> {
    match request.method.to_ascii_uppercase().as_str() {
        "GET" => query_request(request),
        "POST" | "QUERY" => body_request(request),
        _ => Err(HttpResponse::method_not_allowed("use GET, POST or QUERY", "GET, POST, QUERY")),
    }
}

/// A GraphQL request in the query string. async-graphql's `parse_query_string`
/// ignores `operationName`.
fn query_request(request: &HttpRequest) -> Result<Request, HttpResponse> {
    let params = query_params(&request.url);
    let get = |name: &str| params.iter().find(|(n, _)| n == name).map(|(_, value)| value.as_str());
    let query = get("query").ok_or_else(|| HttpResponse::error(400, "missing `query`"))?;
    let mut gql = Request::new(query);
    if let Some(name) = get("operationName") {
        gql = gql.operation_name(name);
    }

    if let Some(variables) = get("variables") {
        let variables =
            serde_json::from_str(variables).map_err(|_| HttpResponse::error(400, "`variables` is not valid JSON"))?;

        gql = gql.variables(Variables::from_json(variables));
    }

    Ok(gql)
}

/// A GraphQL request in a POST or QUERY body.
fn body_request(request: &HttpRequest) -> Result<Request, HttpResponse> {
    if !is_json(request.header("content-type")) {
        return Err(HttpResponse::error(415, "send the request as application/json"));
    }

    request.json()
}

/// Requests that never ran (syntax or validation errors) are 400 in the
/// graphql-response+json media type; plain JSON is always 200.
fn graphql_response(request: &HttpRequest, response: &Response) -> HttpResponse {
    let body = serde_json::to_vec(response).unwrap_or_default();
    if !request.accepts("application/graphql-response+json") {
        return HttpResponse::new(200, JSON, body);
    }

    let status = if never_ran(response) { 400 } else { 200 };
    HttpResponse::new(status, "application/graphql-response+json; charset=utf-8", body)
}

/// Whether a request was refused before a resolver ran. Errors of resolvers
/// have a path, and a timeout or an answer that gets too large ends a request
/// that runs.
pub(crate) fn never_ran(response: &Response) -> bool {
    let ends_a_run = |code: &str| code == ErrorCode::Timeout.name() || code == RESPONSE_TOO_LARGE;
    let of_the_run = |e: &ServerError| !e.path.is_empty() || code_of(e.extensions.as_ref()).is_some_and(ends_a_run);

    response.is_err() && response.data == Value::Null && !response.errors.iter().any(of_the_run)
}
