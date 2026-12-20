//! GraphQL over HTTP, independent of any server framework: hosts turn their
//! request into an [`HttpRequest`] and send back the [`HttpResponse`].
//!
//! Handles GET and POST (JSON) requests, CORS (off unless configured, so a
//! cookie session is never usable cross-site) and, with `graphiql`, serves
//! the GraphiQL explorer to browsers.

use std::sync::Arc;
use std::future::Future;

use async_graphql::parser::types::OperationType;
use futures_util::stream::BoxStream;
use futures_util::StreamExt;

use crate::{Ctx, Error, Rumble};

/// Which other origins may call the API.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
#[serde(rename_all = "camelCase", default)]
pub struct Cors {
    /// Allowed origins, `*` for any (never combined with credentials). `*`
    /// covers HTTP requests only: WebSocket connections and the MCP
    /// endpoint accept listed origins (and the server's own) only, since
    /// browsers send cookies along with those whatever CORS says.
    pub origins: Vec<String>,
    /// Lets the browser send cookies and authorization headers.
    pub credentials: bool,
    /// Request headers the browser may send (default: whatever it asks for).
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub allowed_headers: Option<Vec<String>>,
    /// Seconds a preflight answer may be cached.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub max_age: Option<u32>,
}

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
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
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

impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Body::Bytes(b) => write!(f, "Body::Bytes({})", String::from_utf8_lossy(b)),
            Body::Stream(_) => write!(f, "Body::Stream"),
        }
    }
}

impl HttpResponse {
    pub(crate) fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), content_type.into())],
            body: Body::Bytes(body.into()),
        }
    }

    /// 405 with the methods the route takes.
    pub(crate) fn method_not_allowed(message: impl Into<String>, allow: &str) -> Self {
        let mut res = Self::error(405, message);
        res.headers.push(("allow".into(), allow.into()));
        res
    }

    /// A JSON body with one error, as GraphQL answers.
    pub(crate) fn error(status: u16, message: impl Into<String>) -> Self {
        let body = serde_json::json!({ "errors": [{ "message": message.into() }] });
        Self::new(status, "application/json; charset=utf-8", body.to_string())
    }
}

impl Rumble {
    /// Answers a GraphQL over HTTP request. `context` builds the request
    /// context; it only runs for requests that execute an operation.
    pub async fn handle<F, Fut>(&self, request: HttpRequest, context: F) -> HttpResponse
    where
        F: Fn(&HttpRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Ctx, Error>> + Send + 'static,
    {
        let config = &*self.http_config_arc();
        let origin = request.header("origin").map(str::to_owned);
        if let Some(refused) = self.refuse(&request) {
            return secure(refused);
        }
        if let Some(mcp) = config.mcp.as_ref()
            && crate::mcp::is_metadata_path(mcp, &request.url) && request.method.eq_ignore_ascii_case("GET") {
                let mut response = mcp.oauth.as_ref().expect("metadata path implies oauth").metadata();
                // any client may read it, browsers included
                response.headers.push(("access-control-allow-origin".into(), "*".into()));
                return secure(response);
            }
        if let Some(mcp) = config.mcp.as_ref().filter(|m| crate::mcp::is_mcp_path(m, &request.url))
            && !request.method.eq_ignore_ascii_case("OPTIONS") {
                let mut response = match &mcp.oauth {
                    // no token: tell the client where to sign in
                    Some(oauth) if !crate::mcp::McpOAuth::has_bearer(&request) => {
                        let mut res = HttpResponse::new(401, "application/json", r#"{"error":"sign in first"}"#);
                        res.headers.push(oauth.challenge());
                        res
                    }
                    _ => self.mcp(mcp, &request, context(&request)).await,
                };
                if let (Some(oauth), 401) = (&mcp.oauth, response.status)
                    && !response.headers.iter().any(|(k, _)| k == "www-authenticate") {
                        response.headers.push(oauth.challenge());
                    }
                if let (Some(cors), Some(origin)) = (&config.cors, origin) {
                    cors_headers(cors, &origin, &request, &mut response);
                }
                return secure(compress(config, &request, self.keep_alive(response)));
            }
        let rest = config
            .rest
            .as_ref()
            .filter(|r| !request.method.eq_ignore_ascii_case("OPTIONS") && crate::rest::rest_path(r, &request.url).is_some());
        let mut response = match rest {
            Some(rest) => self.rest(rest, &request, context(&request)).await,
            None => self.respond(config, &request, context).await,
        };
        if let (Some(cors), Some(origin)) = (&config.cors, origin) {
            cors_headers(cors, &origin, &request, &mut response);
        }
        secure(compress(config, &request, self.keep_alive(response)))
    }

    /// Refuses what no route should see: bodies over the limit, and POSTs
    /// that are not JSON. Browsers send those cross-site without asking
    /// (a form, `text/plain`), so this keeps cookie sessions safe from
    /// cross-site request forgery.
    fn refuse(&self, request: &HttpRequest) -> Option<HttpResponse> {
        if let Some(max) = self.inner.limits.max_body_bytes {
            let declared = request.header("content-length").and_then(|l| l.trim().parse::<usize>().ok());
            if request.body.len() > max || declared.is_some_and(|l| l > max) {
                return Some(HttpResponse::error(413, format!("the request body is larger than {max} bytes")));
            }
        }
        if request.method.eq_ignore_ascii_case("POST") && !is_json(request.header("content-type")) {
            return Some(HttpResponse::error(415, "send the request as application/json"));
        }
        None
    }

    /// Sends a comment every 15 seconds on event streams, so proxies don't
    /// cut quiet subscriptions.
    fn keep_alive(&self, mut response: HttpResponse) -> HttpResponse {
        let Some(sleep) = self.inner.sleep.clone() else { return response };
        if let Body::Stream(events) = response.body {
            response.body = Body::Stream(pinging(events, sleep, std::time::Duration::from_secs(15)));
        }
        response
    }

    async fn respond<F, Fut>(&self, config: &HttpConfig, request: &HttpRequest, context: F) -> HttpResponse
    where
        F: Fn(&HttpRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Ctx, Error>> + Send + 'static,
    {
        let gql = match request.method.to_ascii_uppercase().as_str() {
            "OPTIONS" => return HttpResponse { status: 204, headers: vec![], body: Body::Bytes(vec![]) },
            "GET" => self.get_request(config, request).await,
            method @ ("POST" | "QUERY") => body_request(request, method),
            _ => Err(HttpResponse::method_not_allowed("use GET, POST or QUERY", "GET, POST, QUERY")),
        };
        let gql = match gql {
            Ok(gql) => gql,
            Err(response) => return response,
        };
        let subscription = operation(&gql) == Some(OperationType::Subscription);
        if subscription && !request.header("accept").unwrap_or("").contains("text/event-stream") {
            return HttpResponse::error(406, "subscriptions need `accept: text/event-stream` or a WebSocket");
        }
        let ctx = match context(request).await {
            Ok(c) => c,
            Err(e) => return self.context_failed(&e),
        };
        if subscription {
            // live queries build the context again before each run
            let (context, request) = (Arc::new(context), request.clone());
            let refresh: crate::session::Refresh = Arc::new(move || Box::pin(context(&request)));
            return self.sse(self.session_refreshing(ctx, "sse", refresh), gql);
        }
        let response = self.execute(self.session_via(ctx, "graphql"), gql).await;
        json_response(request, &response)
    }

    /// A GraphQL request in the query string; without one, GraphiQL for
    /// browsers (with `graphiql`) and its assets.
    async fn get_request(&self, config: &HttpConfig, request: &HttpRequest) -> Result<async_graphql::Request, HttpResponse> {
        if let (true, Some(assets), Some(name)) = (config.graphiql, &self.ui, crate::ui::asset_name(&request.url)) {
            return Err(crate::ui::serve(assets, name).await);
        }
        let params = query_params(&request.url);
        let get = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let Some(query) = get("query") else {
            let wants_html = request.header("accept").is_some_and(|a| a.contains("text/html"));
            if config.graphiql && wants_html && self.ui.is_some() {
                let path = crate::ui::path_of(&request.url);
                return Err(HttpResponse::new(200, "text/html; charset=utf-8", crate::ui::graphiql(path)));
            }
            return Err(HttpResponse::error(400, "missing `query`"));
        };
        let mut req = async_graphql::Request::new(query);
        if let Some(name) = get("operationName") {
            req = req.operation_name(name);
        }
        if let Some(vars) = get("variables") {
            let vars = serde_json::from_str(&vars).map_err(|_| HttpResponse::error(400, "`variables` is not valid JSON"))?;
            req = req.variables(async_graphql::Variables::from_json(vars));
        }
        // a link or an image could otherwise run mutations with the user's cookies
        refuse_mutation(req)
    }

    /// GraphQL over SSE, distinct connections mode.
    fn sse(&self, session: Arc<crate::Session>, gql: async_graphql::Request) -> HttpResponse {
        let events = self
            .execute_stream(session, gql)
            .map(|r| {
                let data = serde_json::to_string(&r).unwrap_or_default();
                format!("event: next\ndata: {data}\n\n").into_bytes()
            })
            .chain(futures_util::stream::once(async { b"event: complete\ndata:\n\n".to_vec() }));
        HttpResponse {
            status: 200,
            headers: vec![
                ("content-type".into(), "text/event-stream; charset=utf-8".into()),
                ("cache-control".into(), "no-cache".into()),
                ("x-accel-buffering".into(), "no".into()),
            ],
            body: Body::Stream(events.boxed()),
        }
    }
}

/// A GraphQL request in a POST or QUERY body.
fn body_request(request: &HttpRequest, method: &str) -> Result<async_graphql::Request, HttpResponse> {
    if !is_json(request.header("content-type")) {
        return Err(HttpResponse::error(415, "send the request as application/json"));
    }
    let req = serde_json::from_slice::<async_graphql::Request>(&request.body)
        .map_err(|e| HttpResponse::error(400, format!("invalid request body: {e}")))?;
    // QUERY is safe and cacheable, like GET
    if method == "QUERY" {
        return refuse_mutation(req);
    }
    Ok(req)
}

/// Mutations only run on POST.
fn refuse_mutation(req: async_graphql::Request) -> Result<async_graphql::Request, HttpResponse> {
    if operation(&req) == Some(OperationType::Mutation) {
        return Err(HttpResponse::method_not_allowed("mutations need a POST request", "POST"));
    }
    Ok(req)
}


/// Requests that never ran (syntax or validation errors) are 400 in the
/// graphql-response+json media type; plain JSON is always 200.
fn json_response(request: &HttpRequest, response: &async_graphql::Response) -> HttpResponse {
    let graphql_json = request.header("accept").is_some_and(|a| a.contains("application/graphql-response+json"));
    let never_ran = response.data == async_graphql::Value::Null && response.is_err();
    let status = if graphql_json && never_ran { 400 } else { 200 };
    let content_type = if graphql_json {
        "application/graphql-response+json; charset=utf-8"
    } else {
        "application/json; charset=utf-8"
    };
    HttpResponse::new(status, content_type, serde_json::to_vec(response).unwrap_or_default())
}

/// Whether a content type is JSON (`application/json` or `*/*+json`),
/// by its essence: `text/plain; a=json` is not.
pub(crate) fn is_json(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else { return false };
    let essence = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    essence == "application/json" || (essence.starts_with("application/") && essence.ends_with("+json"))
}

/// Gzips a whole body over 1 KiB for a client accepting gzip. Event
/// streams stay as they are: each event must reach the client at once.
fn compress(config: &HttpConfig, request: &HttpRequest, mut response: HttpResponse) -> HttpResponse {
    use std::io::Write;
    const MIN: usize = 1024;
    let Body::Bytes(bytes) = &response.body else { return response };
    let encoded = response.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-encoding"));
    if !config.compression || encoded || bytes.len() < MIN || !accepts_gzip(request.header("accept-encoding")) {
        return response;
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::with_capacity(bytes.len() / 4), flate2::Compression::new(4));
    let Ok(gz) = encoder.write_all(bytes).and_then(|_| encoder.finish()) else { return response };
    response.body = Body::Bytes(gz);
    response.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-length"));
    response.headers.push(("content-encoding".into(), "gzip".into()));
    response.headers.push(("vary".into(), "Accept-Encoding".into()));
    response
}

/// Whether `Accept-Encoding` allows gzip (`gzip`, `x-gzip` or `*`, q > 0).
fn accepts_gzip(header: Option<&str>) -> bool {
    header.is_some_and(|h| {
        h.split(',').any(|part| {
            let mut it = part.split(';');
            let coding = it.next().unwrap_or("").trim().to_ascii_lowercase();
            let q = it
                .find_map(|p| p.trim().strip_prefix("q=").and_then(|q| q.trim().parse::<f32>().ok()))
                .unwrap_or(1.0);
            matches!(coding.as_str(), "gzip" | "x-gzip" | "*") && q > 0.0
        })
    })
}

/// Headers every response gets; HTML pages (GraphiQL, the API reference)
/// also may only load this server's files and can't be framed.
fn secure(mut response: HttpResponse) -> HttpResponse {
    let h = &mut response.headers;
    h.push(("x-content-type-options".into(), "nosniff".into()));
    let html = h.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.starts_with("text/html"));
    if html {
        h.push(("content-security-policy".into(), crate::ui::CSP.into()));
        h.push(("x-frame-options".into(), "DENY".into()));
        h.push(("referrer-policy".into(), "no-referrer".into()));
    }
    response
}

/// Interleaves `: ping` comments into an event stream while it is quiet.
fn pinging(
    events: futures_util::stream::BoxStream<'static, Vec<u8>>,
    sleep: crate::webhook::Sleep,
    every: std::time::Duration,
) -> futures_util::stream::BoxStream<'static, Vec<u8>> {
    use futures_util::future::{select, Either};
    futures_util::stream::unfold(events, move |mut events| {
        let tick = sleep(every);
        async move {
            let next = match select(events.next(), tick).await {
                Either::Left((item, _)) => item,
                Either::Right(_) => Some(b": ping\n\n".to_vec()),
            };
            next.map(|chunk| (chunk, events))
        }
    })
    .boxed()
}

/// The type of the operation a request runs, if it names a valid one.
pub(crate) fn operation(req: &async_graphql::Request) -> Option<OperationType> {
    let doc = async_graphql::parser::parse_query(&req.query).ok()?;
    doc.operations
        .iter()
        .find(|(name, _)| match (&req.operation_name, name) {
            (Some(want), Some(n)) => want == n.as_str(),
            _ => true,
        })
        .map(|(_, op)| op.node.ty)
}

fn cors_headers(cors: &Cors, origin: &str, request: &HttpRequest, response: &mut HttpResponse) {
    let listed = cors.origins.iter().any(|o| o == origin);
    let any = !listed && cors.origins.iter().any(|o| o == "*");
    if !listed && !any {
        return;
    }
    let h = &mut response.headers;
    // `*` never goes with credentials (refused at setup, too)
    if any {
        h.push(("access-control-allow-origin".into(), "*".into()));
    } else {
        h.push(("access-control-allow-origin".into(), origin.into()));
        h.push(("vary".into(), "Origin".into()));
    }
    if listed && cors.credentials {
        h.push(("access-control-allow-credentials".into(), "true".into()));
    }
    if request.method.eq_ignore_ascii_case("OPTIONS") {
        h.push(("access-control-allow-methods".into(), "GET, POST, QUERY, PUT, PATCH, DELETE, OPTIONS".into()));
        let headers = match &cors.allowed_headers {
            Some(list) => Some(list.join(", ")),
            None => request.header("access-control-request-headers").map(str::to_owned),
        };
        if let Some(headers) = headers {
            h.push(("access-control-allow-headers".into(), headers));
        }
        if let Some(age) = cors.max_age {
            h.push(("access-control-max-age".into(), age.to_string()));
        }
    }
}

pub(crate) fn query_params(url: &str) -> Vec<(String, String)> {
    let Some((_, query)) = url.split_once('?') else {
        return vec![];
    };
    let query = query.split('#').next().unwrap_or("");
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(k), decode(v))
        })
        .collect()
}

pub(crate) fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (bytes[i], escaped) {
            (_, Some(b)) => {
                out.push(b);
                i += 3;
                continue;
            }
            (b'+', _) => out.push(b' '),
            (b, _) => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_query_strings() {
        let p = query_params("/graphql?query=%7B%20a%20%7D&x=1+2&bad=%zz&end=%4");
        assert_eq!(p[0], ("query".into(), "{ a }".into()));
        assert_eq!(p[1], ("x".into(), "1 2".into()));
        assert_eq!(p[2], ("bad".into(), "%zz".into()));
        assert_eq!(p[3], ("end".into(), "%4".into()));
    }

    #[test]
    fn negotiates_gzip() {
        assert!(accepts_gzip(Some("gzip, deflate, br, zstd")));
        assert!(accepts_gzip(Some("br;q=1.0, gzip;q=0.8")));
        assert!(!accepts_gzip(Some("gzip;q=0, br")));
        assert!(!accepts_gzip(Some("identity")));
        assert!(!accepts_gzip(None));
    }

    #[test]
    fn json_by_essence() {
        assert!(is_json(Some("application/json; charset=utf-8")));
        assert!(is_json(Some("application/graphql-response+json")));
        assert!(!is_json(Some("text/plain; a=json")));
        assert!(!is_json(None));
    }

    #[tokio::test]
    async fn pings_quiet_streams() {
        let sleep: crate::webhook::Sleep = Arc::new(|d| Box::pin(tokio::time::sleep(d)));
        let (tx, rx) = futures_channel::mpsc::unbounded::<Vec<u8>>();
        let mut out = pinging(rx.boxed(), sleep, std::time::Duration::from_millis(20));
        assert_eq!(out.next().await, Some(b": ping\n\n".to_vec()));
        tx.unbounded_send(b"event".to_vec()).unwrap();
        assert_eq!(out.next().await, Some(b"event".to_vec()));
        drop(tx);
        assert_eq!(out.next().await, None);
    }
}
