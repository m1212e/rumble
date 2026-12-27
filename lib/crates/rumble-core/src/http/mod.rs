//! GraphQL over HTTP, independent of any server framework: hosts turn their
//! request into an [`HttpRequest`] and send back the [`HttpResponse`].
//!
//! Handles GET and POST (JSON) requests, CORS (off unless configured, so a
//! cookie session is never usable cross-site) and, with `graphiql`, serves
//! the GraphiQL explorer to browsers.

mod compression;
mod cors;
mod events;
pub(crate) mod url;

use std::fmt;
use std::sync::Arc;

use async_graphql::parser::types::OperationType;
use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use serde::de::DeserializeOwned;
use serde_json::{Value as Json, json};

use self::compression::compress;
use self::url::query_params;
use crate::error::INTERNAL_SERVER_ERROR;
use crate::rest::Incoming;
use crate::session::{Refresh, Transport};
use crate::{Ctx, Engine, Error, ErrorCode, Session, ui};

pub use self::cors::Cors;

const JSON: &str = "application/json; charset=utf-8";

#[derive(Clone, Debug)]
pub struct HttpConfig {
    /// `None` sends no CORS headers at all.
    pub cors: Option<Cors>,

    /// Serves GraphiQL to browsers that GET the endpoint without a query.
    pub graphiql: bool,

    /// Serves REST routes (see [`crate::rest`]) next to GraphQL.
    pub rest: Option<crate::rest::RestConfig>,

    /// Serves the API as MCP tools for AI agents (see [`crate::mcp`]).
    pub mcp: Option<crate::mcp::McpConfig>,

    /// Compresses responses over 1 KiB with gzip when the client accepts it.
    pub compression: bool,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self { cors: None, graphiql: false, rest: None, mcp: None, compression: true }
    }
}

#[derive(Clone, Debug, Default)]
pub struct HttpRequest {
    pub method: String,

    /// Path and query string, or a full URL.
    pub url: String,

    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Whether the request has this method, in whatever case.
    pub(crate) fn is(&self, method: &str) -> bool {
        self.method.eq_ignore_ascii_case(method)
    }

    /// Whether the client named this media type in its `accept` header.
    pub(crate) fn accepts(&self, media_type: &str) -> bool {
        self.header("accept").is_some_and(|accept| accept.contains(media_type))
    }

    /// The JSON body, or the answer to one that can't be read.
    pub(crate) fn json<T: DeserializeOwned>(&self) -> Result<T, HttpResponse> {
        serde_json::from_slice(&self.body).map_err(|e| HttpResponse::error(400, format!("invalid request body: {e}")))
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

/// A response body: whole, or a stream of server-sent events for
/// subscriptions, sent as it comes.
pub enum Body {
    Bytes(Vec<u8>),
    Stream(BoxStream<'static, Vec<u8>>),
}

impl Body {
    /// The whole body; `None` for a stream.
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Body::Bytes(b) => Some(b),
            Body::Stream(_) => None,
        }
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Body::Bytes(b) => write!(f, "Body::Bytes({})", String::from_utf8_lossy(b)),
            Body::Stream(_) => write!(f, "Body::Stream"),
        }
    }
}

impl HttpResponse {
    pub(crate) fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self { status, headers: vec![("content-type".into(), content_type.into())], body: Body::Bytes(body.into()) }
    }

    pub(crate) fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub(crate) fn json(status: u16, body: &Json) -> Self {
        Self::new(status, JSON, body.to_string())
    }

    /// A page, which may only load this server's files and can't be framed.
    pub(crate) fn html(page: String) -> Self {
        Self::new(200, "text/html; charset=utf-8", page)
            .with_header("content-security-policy", ui::CSP)
            .with_header("x-frame-options", "DENY")
            .with_header("referrer-policy", "no-referrer")
    }

    /// Adds the headers every response gets.
    fn secured(self) -> Self {
        self.with_header("x-content-type-options", "nosniff")
    }

    /// 405 with the methods the route takes.
    pub(crate) fn method_not_allowed(message: impl Into<String>, allow: &str) -> Self {
        Self::error(405, message).with_header("allow", allow)
    }

    /// A JSON body with one error, as GraphQL answers.
    pub(crate) fn error(status: u16, message: impl Into<String>) -> Self {
        Self::json(status, &json!({ "errors": [{ "message": message.into() }] }))
    }
}

impl Engine {
    /// Answers a GraphQL over HTTP request. `context` builds the request
    /// context; it only runs for requests that execute an operation.
    pub async fn handle<F, Fut>(&self, request: HttpRequest, context: F) -> HttpResponse
    where
        F: Fn(&HttpRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Ctx, Error>> + Send + 'static,
    {
        if let Some(refused) = self.refuse(&request) {
            return refused.secured();
        }

        if let Some(metadata) = self.oauth_metadata(&request) {
            return metadata.secured();
        }

        let request = Arc::new(request);
        let mut response = self.route(&request, context).await;
        self.allow_origin(&request, &mut response);

        let response = response.kept_alive(&self.shared.runtime);
        if self.http.compression { compress(&request, response).secured() } else { response.secured() }
    }

    /// Refuses what no route should see: bodies over the limit, and POSTs
    /// that are not JSON. Browsers send those cross-site without asking
    /// (a form, `text/plain`), so this keeps cookie sessions safe from
    /// cross-site request forgery.
    fn refuse(&self, request: &HttpRequest) -> Option<HttpResponse> {
        if let Some(max) = self.shared.limits.max_body_bytes {
            let declared = request.header("content-length").and_then(|l| l.trim().parse::<usize>().ok());
            if request.body.len() > max || declared.is_some_and(|l| l > max) {
                return Some(HttpResponse::error(413, format!("the request body is larger than {max} bytes")));
            }
        }

        if request.is("POST") && !is_json(request.header("content-type")) {
            return Some(HttpResponse::error(415, "send the request as application/json"));
        }

        None
    }

    /// Answers by path: MCP, REST, and GraphQL everywhere else.
    async fn route<F, Fut>(&self, request: &Arc<HttpRequest>, context: F) -> HttpResponse
    where
        F: Fn(&HttpRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Ctx, Error>> + Send + 'static,
    {
        // a preflight: the CORS headers are the answer
        if request.is("OPTIONS") {
            return HttpResponse { status: 204, headers: vec![], body: Body::Bytes(vec![]) };
        }

        // subscriptions outlast the request, and build the context again
        // before each run
        let caller = request.clone();
        let context: Refresh = Arc::new(move || Box::pin(context(&caller)));

        if let Some(mcp) = self.http.mcp.as_ref().filter(|mcp| mcp.at(&request.url)) {
            return self.mcp(mcp, request, context).await;
        }

        if let Some(rest) = &self.http.rest
            && let Some(path) = rest.path_below(&request.url)
        {
            return self.rest(rest, path, Incoming { request, context }).await;
        }

        self.graphql(request, context).await
    }

    async fn graphql(&self, request: &HttpRequest, context: Refresh) -> HttpResponse {
        let read = match request.method.to_ascii_uppercase().as_str() {
            "GET" => match self.graphiql(request).await {
                Some(page) => return page,
                None => query_request(request),
            },
            "POST" | "QUERY" => body_request(request),
            _ => Err(HttpResponse::method_not_allowed("use GET, POST or QUERY", "GET, POST, QUERY")),
        };

        let mut gql = match read {
            Ok(gql) => gql,
            Err(response) => return response,
        };

        let kind = self.operation(&mut gql).map(|operation| operation.kind);
        // GET and QUERY are safe: a link or an image could otherwise run
        // mutations with the user's cookies
        if kind == Some(OperationType::Mutation) && !request.is("POST") {
            return HttpResponse::method_not_allowed("mutations need a POST request", "POST");
        }

        let subscription = kind == Some(OperationType::Subscription);
        if subscription && !request.accepts("text/event-stream") {
            return HttpResponse::error(406, "subscriptions need `accept: text/event-stream` or a WebSocket");
        }

        let ctx = match context().await {
            Ok(c) => c,
            Err(e) => return self.context_failed(&e),
        };

        if subscription {
            return self.sse(self.session_refreshing(ctx, Transport::Sse, context), gql);
        }

        let response = self.execute(self.session_via(ctx, Transport::GraphQl), gql).await;
        graphql_response(request, &response)
    }

    /// GraphiQL for browsers that GET the endpoint without a query, and its files.
    async fn graphiql(&self, request: &HttpRequest) -> Option<HttpResponse> {
        let assets = self.ui.as_ref().filter(|_| self.http.graphiql)?;
        if let Some(name) = ui::asset_name(&request.url) {
            return Some(ui::serve(assets, name).await);
        }

        let asks = query_params(&request.url).iter().any(|(name, _)| name == "query");
        (!asks && request.accepts("text/html")).then(|| HttpResponse::html(ui::graphiql(url::path(&request.url))))
    }

    /// GraphQL over SSE, distinct connections mode.
    fn sse(&self, session: Arc<Session>, gql: async_graphql::Request) -> HttpResponse {
        let events = self.execute_stream(session, gql).map(|response| {
            let data = serde_json::to_string(&response).unwrap_or_default();
            format!("event: next\ndata: {data}\n\n").into_bytes()
        });

        HttpResponse::event_stream(events.chain(stream::once(async { b"event: complete\ndata:\n\n".to_vec() })))
    }

    /// Answers a request whose context failed.
    pub(crate) fn context_failed(&self, e: &Error) -> HttpResponse {
        let (status, message) = self.context_failure(e);
        let code = match e.code() {
            Some(code) => code.name(),
            None if status == 401 => ErrorCode::Unauthenticated.name(),
            None => INTERNAL_SERVER_ERROR,
        };

        HttpResponse::json(status, &json!({ "errors": [{ "message": message, "extensions": { "code": code } }] }))
    }
}

/// A GraphQL request in the query string.
fn query_request(request: &HttpRequest) -> Result<async_graphql::Request, HttpResponse> {
    let params = query_params(&request.url);
    let get = |name: &str| params.iter().find(|(n, _)| n == name).map(|(_, value)| value.as_str());
    let query = get("query").ok_or_else(|| HttpResponse::error(400, "missing `query`"))?;
    let mut gql = async_graphql::Request::new(query);
    if let Some(name) = get("operationName") {
        gql = gql.operation_name(name);
    }

    if let Some(variables) = get("variables") {
        let variables =
            serde_json::from_str(variables).map_err(|_| HttpResponse::error(400, "`variables` is not valid JSON"))?;

        gql = gql.variables(async_graphql::Variables::from_json(variables));
    }

    Ok(gql)
}

/// A GraphQL request in a POST or QUERY body.
fn body_request(request: &HttpRequest) -> Result<async_graphql::Request, HttpResponse> {
    if !is_json(request.header("content-type")) {
        return Err(HttpResponse::error(415, "send the request as application/json"));
    }

    request.json()
}

/// Requests that never ran (syntax or validation errors) are 400 in the
/// graphql-response+json media type; plain JSON is always 200.
fn graphql_response(request: &HttpRequest, response: &async_graphql::Response) -> HttpResponse {
    let body = serde_json::to_vec(response).unwrap_or_default();
    if !request.accepts("application/graphql-response+json") {
        return HttpResponse::new(200, JSON, body);
    }

    let status = if never_ran(response) { 400 } else { 200 };
    HttpResponse::new(status, "application/graphql-response+json; charset=utf-8", body)
}

/// Whether a request was refused before a resolver ran. Errors of resolvers
/// have a path, and a timeout ends a request that runs.
pub(crate) fn never_ran(response: &async_graphql::Response) -> bool {
    let of_the_run = |e: &async_graphql::ServerError| {
        !e.path.is_empty() || error_code(e).is_some_and(|code| code == ErrorCode::Timeout.name())
    };

    response.is_err() && response.data == async_graphql::Value::Null && !response.errors.iter().any(of_the_run)
}

/// The `extensions.code` of an error.
pub(crate) fn error_code(e: &async_graphql::ServerError) -> Option<&str> {
    match e.extensions.as_ref()?.get("code")? {
        async_graphql::Value::String(code) => Some(code),
        _ => None,
    }
}

/// Whether a content type is JSON (`application/json` or `*/*+json`),
/// by its essence: `text/plain; a=json` is not.
pub(crate) fn is_json(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else { return false };
    let essence = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    essence == "application/json" || (essence.starts_with("application/") && essence.ends_with("+json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_by_essence() {
        assert!(is_json(Some("application/json; charset=utf-8")));
        assert!(is_json(Some("application/graphql-response+json")));
        assert!(!is_json(Some("text/plain; a=json")));
        assert!(!is_json(None));
    }
}
