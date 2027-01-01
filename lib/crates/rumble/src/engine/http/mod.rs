//! GraphQL over HTTP, independent of any server framework: hosts turn their
//! request into an [`HttpRequest`] and send back the [`HttpResponse`].
//!
//! Handles GET and POST (JSON) requests, CORS (off unless configured, so a
//! cookie session is never usable cross-site) and, with `api_docs`, serves
//! the GraphiQL explorer to browsers.

mod compression;
mod cors;
mod events;
mod graphql;
mod message;
pub(crate) mod url;

use std::sync::Arc;

use serde_json::json;

use self::compression::compress;
use self::message::is_json;
use crate::engine::error::INTERNAL_SERVER_ERROR;
use crate::engine::mcp::McpConfig;
use crate::engine::rest::{Incoming, RestConfig};
use crate::engine::session::Refresh;
use crate::engine::{Ctx, Engine, Error, ErrorCode};

pub use self::cors::Cors;
pub(crate) use self::graphql::never_ran;
pub use self::message::{Body, HttpRequest, HttpResponse};

#[derive(Clone, Debug)]
pub struct HttpConfig {
    /// `None` sends no CORS headers at all.
    pub cors: Option<Cors>,

    /// Serves REST routes (see [`crate::engine::rest`]) next to GraphQL.
    pub rest: Option<RestConfig>,

    /// Serves the API as MCP tools for AI agents (see [`crate::engine::mcp`]).
    pub mcp: Option<McpConfig>,

    /// Compresses responses over 1 KiB with gzip when the client accepts it.
    pub compression: bool,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self { cors: None, rest: None, mcp: None, compression: true }
    }
}

impl HttpConfig {
    /// The MCP endpoint, if `url` addresses it.
    pub(crate) fn mcp_at(&self, url: &str) -> Option<&McpConfig> {
        self.mcp.as_ref().filter(|mcp| mcp.at(url))
    }

    /// Whether `url` addresses the MCP endpoint.
    pub fn is_mcp(&self, url: &str) -> bool {
        self.mcp_at(url).is_some()
    }
}

impl Engine {
    /// Answers a GraphQL over HTTP request. `context` builds the request
    /// context. It doesn't run for requests that are refused whoever sent them,
    /// e.g. for a document over the limits.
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

    /// Whether answering it takes the context of its caller.
    #[cfg(all(feature = "runtime-schema", feature = "tower"))]
    pub(crate) fn asks_for_context(&self, request: &HttpRequest) -> bool {
        !request.is("OPTIONS") && self.refuse(request).is_none() && self.oauth_metadata(request).is_none()
    }

    /// Whether it goes to the GraphQL endpoint, as [`Self::route`] decides.
    #[cfg(all(feature = "runtime-schema", feature = "tower"))]
    pub(crate) fn is_document(&self, request: &HttpRequest) -> bool {
        let is_rest = self.http.rest.as_ref().is_some_and(|rest| rest.path_below(&request.url).is_some());
        !is_rest && !self.http.is_mcp(&request.url)
    }

    /// The answer to a request that no engine could be found for.
    #[cfg(feature = "tower")]
    pub(crate) fn never_chosen_http(&self, request: &HttpRequest, e: &Error) -> HttpResponse {
        if e.is_internal() {
            tracing::error!(error = %e, "the API for this request could not be built");
        }

        let status = e.code().map_or(if e.is_internal() { 500 } else { 400 }, ErrorCode::status);
        let mut response = HttpResponse::error(status, self.conceal(e));
        self.allow_origin(request, &mut response);
        response.secured()
    }

    /// Refuses what no route should see: bodies over the limit, and POSTs
    /// that are not JSON. Browsers send those cross-site without asking
    /// (a form, `text/plain`), so this keeps cookie sessions safe from
    /// cross-site request forgery.
    fn refuse(&self, request: &HttpRequest) -> Option<HttpResponse> {
        if let Some(max) = self.shared.limits.max_body_bytes
            && (request.body.len() > max || request.declared_length().is_some_and(|length| length > max))
        {
            return Some(HttpResponse::error(413, format!("the request body is larger than {max} bytes")));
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

        if let Some(mcp) = self.http.mcp_at(&request.url) {
            return self.mcp(mcp, request, context).await;
        }

        if let Some(rest) = &self.http.rest
            && let Some(path) = rest.path_below(&request.url)
        {
            return self.rest(rest, path, Incoming { request, context }).await;
        }

        self.graphql(request, context).await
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
