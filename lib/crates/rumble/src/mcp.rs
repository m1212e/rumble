//! MCP (Model Context Protocol) over Streamable HTTP: the API as tools for
//! AI agents, generated from the schema like the REST routes.
//!
//! - Every root query field is a tool (`posts`, `post`, `postsCount`, your
//!   own query fields); mutation fields with [`McpConfig::mutations`], or
//!   one by one ([`crate::McpTool`], optionally confirmed: the first call
//!   answers with a preview, the agent calls again with `confirm: true`).
//! - Tool arguments are the field's arguments, as JSON Schema. A call runs
//!   the field through the normal engine with the caller's context, so
//!   abilities, masks and app filters apply. Related rows come in full for
//!   [`McpConfig::relation_depth`] levels, then as their keys.
//! - Callers over MCP are AI callers: what is hidden from AI
//!   ([`crate::Registry::hide_from_ai`]) is not shown, and tools and fields
//!   of hidden models and columns are left out.
//!
//! - Every single-row query (`post(id)`) is a resource template
//!   (`rumble://post/{id}`): `resources/read` returns the row as JSON, and
//!   `subscriptions/listen` with `resourceSubscriptions` streams
//!   `notifications/resources/updated` whenever a subscribed row changes
//!   (a query subscription per URI, through the caller's abilities).
//!
//! Speaks protocol 2026-07-28 (stateless, `server/discover`) and the
//! `initialize` based versions before it. Answers with JSON; only
//! `subscriptions/listen` (2026-07-28) streams, as server-sent events.

use serde_json::{Map, Value as Json, json};

use crate::http::{HttpRequest, HttpResponse};
use crate::rest::{Kind, Route, named, named_schema, type_schema};
use crate::{Ctx, Engine, Error};

/// Protocol versions without the `initialize` handshake.
const MODERN: &[&str] = &["2026-07-28"];
/// Versions with the handshake, newest first.
const LEGACY: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";

/// The MCP endpoint.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
#[serde(rename_all = "camelCase", default)]
pub struct McpConfig {
    /// Where the endpoint is served (default `/mcp`).
    pub path: String,
    /// Offers mutation fields as tools too (default: queries only).
    pub mutations: bool,
    /// Levels of relations returned in full before related rows come as
    /// their keys (default 1).
    pub relation_depth: usize,
    /// The server name agents see (default `rumble`).
    pub name: String,
    /// The server version agents see.
    pub version: String,
    /// Tells agents how to use the tools.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub instructions: Option<String>,
    /// Browser origins that may call the endpoint, besides the listed CORS
    /// origins (`*` does not count). MCP clients that are programs send no
    /// origin and need none.
    pub allowed_origins: Vec<String>,
    /// Sign-in with OAuth 2.1: the endpoint becomes a protected resource
    /// (RFC 9728), so MCP clients find your authorization server and send
    /// its access tokens. Checking a token stays in your context function:
    /// fail it with an unauthenticated error and the client is asked to
    /// sign in again. Only requests to this endpoint count as AI callers
    /// by themselves: a context function that accepts these tokens on the
    /// GraphQL and REST endpoints too should check the token's audience,
    /// or mark its callers with `isAI`, so what is hidden from AI stays
    /// hidden there.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub oauth: Option<McpOAuth>,
    /// Signs the tokens that confirm a tool call after its preview. Set the
    /// same secret on every instance serving the endpoint, so a preview of
    /// one instance confirms on another (default: a secret per instance).
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub confirm_secret: Option<String>,
}

/// One tool call over MCP, for an audit log (see `Builder::on_mcp_call`).
#[derive(Clone, Debug)]
pub struct McpCall {
    /// The tool, i.e. the root field.
    pub tool: String,
    /// The arguments as the agent sent them.
    pub arguments: Json,
    /// `done`, `preview` (a confirmed tool that was not confirmed yet) or
    /// `failed`.
    pub outcome: &'static str,
    /// What failed, for `failed`.
    pub error: Option<String>,
}

/// Sees every MCP tool call with the caller's context.
pub type McpCallHook = std::sync::Arc<dyn Fn(McpCall, &Ctx) + Send + Sync>;

/// The endpoint as an OAuth protected resource.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
#[serde(rename_all = "camelCase", default)]
pub struct McpOAuth {
    /// The endpoint's public URL, which tokens must be issued for, e.g.
    /// `https://app.example.org/mcp`.
    pub resource: String,
    /// Issuer URLs of the authorization servers that sign callers in.
    pub authorization_servers: Vec<String>,
    /// Scopes clients may ask for.
    pub scopes_supported: Vec<String>,
    /// A name for the resource that sign-in screens show.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub resource_name: Option<String>,
}

impl McpOAuth {
    /// Where the metadata is served: the well-known prefix before the
    /// resource's path (`/.well-known/oauth-protected-resource/mcp`).
    pub fn metadata_path(&self) -> String {
        format!("/.well-known/oauth-protected-resource{}", url_path(&self.resource).trim_end_matches('/'))
    }

    fn metadata_url(&self) -> String {
        let origin = match self.resource.find("://") {
            Some(i) => match self.resource[i + 3..].find('/') {
                Some(j) => &self.resource[..i + 3 + j],
                None => &self.resource,
            },
            None => "",
        };
        format!("{origin}{}", self.metadata_path())
    }

    /// The `WWW-Authenticate` header of a 401, pointing clients at the metadata.
    pub(crate) fn challenge(&self) -> (String, String) {
        ("www-authenticate".into(), format!("Bearer resource_metadata=\"{}\"", self.metadata_url()))
    }

    /// The protected resource metadata document.
    pub(crate) fn metadata(&self) -> HttpResponse {
        let mut doc = json!({
            "resource": self.resource,
            "authorization_servers": self.authorization_servers,
            "bearer_methods_supported": ["header"],
        });
        if !self.scopes_supported.is_empty() {
            doc["scopes_supported"] = json!(self.scopes_supported);
        }
        if let Some(name) = &self.resource_name {
            doc["resource_name"] = json!(name);
        }
        let mut res = HttpResponse::new(200, "application/json", doc.to_string());
        res.headers.push(("cache-control".into(), "max-age=3600".into()));
        res
    }

    /// Whether a request carries a bearer token at all.
    pub(crate) fn has_bearer(request: &HttpRequest) -> bool {
        request.header("authorization").is_some_and(|a| a.len() > 7 && a[..7].eq_ignore_ascii_case("bearer "))
    }
}

/// The path of a URL, without query or fragment.
fn url_path(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or("");
    match path.find("://") {
        Some(i) => path[i + 3..].find('/').map(|j| &path[i + 3 + j..]).unwrap_or("/"),
        None => path,
    }
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            path: "/mcp".into(),
            mutations: false,
            relation_depth: 1,
            name: "rumble".into(),
            version: "1.0.0".into(),
            instructions: None,
            allowed_origins: vec![],
            oauth: None,
            confirm_secret: None,
        }
    }
}

impl McpConfig {
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    /// Offers mutation fields as tools too.
    pub fn mutations(mut self) -> Self {
        self.mutations = true;
        self
    }

    pub fn relation_depth(mut self, depth: usize) -> Self {
        self.relation_depth = depth;
        self
    }

    pub fn name(mut self, name: impl Into<String>, version: impl Into<String>) -> Self {
        self.name = name.into();
        self.version = version.into();
        self
    }

    pub fn instructions(mut self, text: impl Into<String>) -> Self {
        self.instructions = Some(text.into());
        self
    }

    pub fn allowed_origins<S: Into<String>>(mut self, origins: impl IntoIterator<Item = S>) -> Self {
        self.allowed_origins = origins.into_iter().map(Into::into).collect();
        self
    }
}

/// Whether `url` addresses the MCP endpoint.
pub fn is_mcp_path(config: &McpConfig, url: &str) -> bool {
    url_path(url).trim_end_matches('/') == config.path.trim_end_matches('/')
}

/// Whether `url` addresses the endpoint's OAuth metadata.
pub fn is_metadata_path(config: &McpConfig, url: &str) -> bool {
    config.oauth.as_ref().is_some_and(|o| url_path(url).trim_end_matches('/') == o.metadata_path())
}

/// A JSON-RPC error answer.
struct Fail {
    status: u16,
    code: i64,
    message: String,
    data: Option<Json>,
}

impl Fail {
    fn new(status: u16, code: i64, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into(), data: None }
    }
}

/// How a request speaks the protocol.
struct Call<'a> {
    method: &'a str,
    params: Map<String, Json>,
    /// Protocol 2026-07-28 or later: every result names the server.
    modern: bool,
}

impl Engine {
    /// Answers a request to the MCP endpoint.
    pub(crate) async fn mcp(
        &self,
        config: &McpConfig,
        request: &HttpRequest,
        ctx: impl std::future::Future<Output = Result<Ctx, Error>>,
    ) -> HttpResponse {
        if !self.origin_allowed(config, request) {
            return rpc_error(&Json::Null, Fail::new(403, -32600, "origin not allowed"));
        }
        if !request.method.eq_ignore_ascii_case("POST") {
            let mut res = HttpResponse::new(405, "text/plain; charset=utf-8", "use POST");
            res.headers.push(("allow".into(), "POST".into()));
            return res;
        }
        let Ok(Json::Object(body)) = serde_json::from_slice::<Json>(&request.body) else {
            return rpc_error(&Json::Null, Fail::new(400, -32700, "send one JSON-RPC message as a JSON object"));
        };
        let Some(id) = body.get("id").cloned() else {
            // a notification: nothing to answer
            return HttpResponse::new(202, "text/plain; charset=utf-8", "");
        };
        let method = body.get("method").and_then(Json::as_str).unwrap_or("");
        let params = match body.get("params") {
            Some(Json::Object(p)) => p.clone(),
            _ => Map::new(),
        };
        let call = match check(request, method, params) {
            Ok(call) => call,
            Err(fail) => return rpc_error(&id, fail),
        };
        let span = self.mcp_span(&call, &id);
        if call.method == "subscriptions/listen" && call.modern {
            let listened =
                tracing::Instrument::instrument(self.listen(config, &id, &call.params, ctx), span.clone()).await;
            return match listened {
                Ok(res) => res,
                Err(fail) => failed(&span, &id, fail),
            };
        }
        match tracing::Instrument::instrument(self.dispatch(config, &call, ctx), span.clone()).await {
            Ok(mut result) => {
                result.insert("resultType".into(), "complete".into());
                if call.modern {
                    let meta = result.entry("_meta").or_insert_with(|| json!({}));
                    meta["io.modelcontextprotocol/serverInfo"] =
                        json!({ "name": config.name, "version": config.version });
                }
                json_rpc(200, json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
            Err(fail) => failed(&span, &id, fail),
        }
    }

    /// The span of one MCP request (OpenTelemetry's MCP conventions), named
    /// after the method and its target, e.g. `tools/call users`.
    fn mcp_span(&self, call: &Call<'_>, id: &Json) -> tracing::Span {
        use tracing::field::Empty;
        let span = crate::telemetry::span!(
            "mcp.request",
            otel.name = Empty,
            otel.kind = "server",
            rumble.instance = self.inner.instance.as_str(),
            mcp.method.name = call.method,
            jsonrpc.request.id = %id,
            gen_ai.tool.name = Empty,
            mcp.resource.uri = Empty,
            rpc.response.status_code = Empty,
        );
        let target = match call.method {
            "tools/call" => call.params.get("name").and_then(Json::as_str).inspect(|n| {
                span.record("gen_ai.tool.name", n);
            }),
            "resources/read" => call.params.get("uri").and_then(Json::as_str).inspect(|u| {
                span.record("mcp.resource.uri", u);
            }),
            _ => None,
        };
        match target {
            Some(t) => span.record("otel.name", format!("{} {t}", call.method)),
            None => span.record("otel.name", call.method),
        };
        span
    }

    async fn dispatch(
        &self,
        config: &McpConfig,
        call: &Call<'_>,
        ctx: impl std::future::Future<Output = Result<Ctx, Error>>,
    ) -> Result<Map<String, Json>, Fail> {
        // updates of resources stream over `subscriptions/listen`, new in 2026-07-28
        let capabilities = json!({
            "tools": { "listChanged": false },
            "resources": { "subscribe": call.modern, "listChanged": false },
        });
        let result = match call.method {
            "initialize" => {
                let asked = call.params.get("protocolVersion").and_then(Json::as_str).unwrap_or("");
                let version = if LEGACY.contains(&asked) { asked } else { LEGACY[0] };
                json!({
                    "protocolVersion": version,
                    "capabilities": capabilities,
                    "serverInfo": { "name": config.name, "version": config.version },
                    "instructions": config.instructions,
                })
            }
            "ping" => json!({}),
            "server/discover" => json!({
                "supportedVersions": MODERN.iter().chain(LEGACY).collect::<Vec<_>>(),
                "capabilities": capabilities,
                "instructions": config.instructions,
                "ttlMs": 60_000,
                "cacheScope": "public",
            }),
            "tools/list" => json!({ "tools": self.mcp_tools(config), "ttlMs": 60_000, "cacheScope": "public" }),
            "tools/call" => self.call_tool(config, &call.params, ctx).await?,
            "resources/list" => json!({ "resources": [], "ttlMs": 60_000, "cacheScope": "public" }),
            "resources/templates/list" => {
                json!({ "resourceTemplates": self.resource_templates(), "ttlMs": 60_000, "cacheScope": "public" })
            }
            "resources/read" => self.read_resource(config, &call.params, ctx).await?,
            other => {
                let status = if call.modern { 404 } else { 200 };
                return Err(Fail::new(status, -32601, format!("unknown method `{other}`")));
            }
        };
        let Json::Object(mut result) = result else { unreachable!() };
        result.retain(|_, v| !v.is_null());
        Ok(result)
    }

    /// The routes offered as tools.
    fn tool_routes<'a>(&'a self, config: &'a McpConfig) -> impl Iterator<Item = &'a Route> {
        self.routes.iter().filter(move |r| match r.kind {
            Kind::Query => true,
            Kind::Mutation => config.mutations || self.mcp_tools.contains_key(&r.field),
            Kind::Subscription => false,
        } && !self.ai_hide.types.contains(named(&r.ty)))
    }

    /// Whether `route` runs only once the agent confirms it.
    fn confirms(&self, route: &Route) -> bool {
        route.kind == Kind::Mutation && self.mcp_tools.get(&route.field).is_some_and(|t| t.confirm)
    }

    fn mcp_tools(&self, config: &McpConfig) -> Vec<Json> {
        let registry = self.schema.registry();
        self.tool_routes(config)
            .map(|r| {
                let mut used = Vec::new();
                let mut props = Map::new();
                let mut required = Vec::new();
                for (name, ty) in &r.args {
                    props.insert(name.clone(), type_schema(registry, ty, &mut used));
                    if ty.ends_with('!') {
                        required.push(name.clone());
                    }
                }
                let mut defs = Map::new();
                let mut i = 0;
                while i < used.len() {
                    let name = used[i].clone();
                    if let Some(s) = named_schema(registry, &name, &mut used) {
                        defs.insert(name, s);
                    }
                    i += 1;
                }
                let confirm = self.confirms(r);
                if confirm {
                    props.insert(
                        CONFIRM.into(),
                        json!({
                            "type": "string",
                            "description": "Leave out to get a preview of what would happen and a confirmation token; send that token, with the same arguments, once the user agreed."
                        }),
                    );
                }
                let mut input = json!({ "type": "object", "properties": props, "required": required });
                if !defs.is_empty() {
                    input["$defs"] = Json::Object(defs);
                }
                // the OpenAPI helpers point at components; tools carry $defs
                let input: Json = serde_json::from_str(&input.to_string().replace("#/components/schemas/", "#/$defs/"))
                    .unwrap_or_default();
                let query = r.kind == Kind::Query;
                let description = r.description.clone().unwrap_or_else(|| {
                    format!("{} `{}`, returning {}.", if query { "Reads" } else { "Runs the mutation" }, r.field, r.ty)
                });
                json!({
                    "name": r.field,
                    "description": description,
                    "inputSchema": input,
                    "annotations": {
                        "readOnlyHint": query,
                        "idempotentHint": query,
                        "destructiveHint": !query && (confirm || r.field.starts_with("delete")),
                        "openWorldHint": false,
                    },
                })
            })
            .collect()
    }

    async fn call_tool(
        &self,
        config: &McpConfig,
        params: &Map<String, Json>,
        ctx: impl std::future::Future<Output = Result<Ctx, Error>>,
    ) -> Result<Json, Fail> {
        let name = params.get("name").and_then(Json::as_str).unwrap_or("");
        let Some(route) = self.tool_routes(config).find(|r| r.field == name) else {
            return Err(Fail::new(200, -32602, format!("unknown tool `{name}`")));
        };
        let ctx = self.mcp_context(ctx).await?;
        let sent = params.get("arguments").cloned().unwrap_or(Json::Null);
        let (result, outcome, error) = self.run_tool(config, route, &sent, ctx.clone()).await;
        if let Some(hook) = &self.mcp_call_hook {
            hook(McpCall { tool: route.field.clone(), arguments: sent, outcome, error }, &ctx);
        }
        Ok(result)
    }

    /// A tool's result, its outcome and what failed.
    async fn run_tool(
        &self,
        config: &McpConfig,
        route: &Route,
        sent: &Json,
        ctx: Ctx,
    ) -> (Json, &'static str, Option<String>) {
        let failed = |message: String| (tool_error(&message), "failed", Some(message));
        let mut args = match sent {
            Json::Object(a) => a.clone(),
            Json::Null => Map::new(),
            _ => return failed("send the arguments as an object".into()),
        };
        // a confirmed tool runs with the token its preview handed out
        let mut claimed = None;
        if self.confirms(route) {
            let secret = self.mcp_secret(config);
            let now = self.clock.as_ref().map_or(0.0, |c| c());
            let plain = args_without_confirm(&args);
            match args.remove(CONFIRM) {
                None => {
                    let token = confirm_token(&secret, &route.field, &plain, now + CONFIRM_MS, &self.nonce());
                    return (preview(route, &args, &token), "preview", None);
                }
                Some(Json::String(sent)) if valid_token(&secret, &route.field, &plain, &sent, now) => {
                    let expires = sent.split('.').next().and_then(|e| e.parse().ok()).unwrap_or(0.0);
                    if !self.mcp_confirmed.claim(&sent, expires, now) {
                        return failed(format!(
                            "this confirmation of `{}` was used already: preview it again",
                            route.field
                        ));
                    }
                    claimed = Some(sent);
                }
                Some(_) => {
                    return failed(format!(
                        "`{}` needs the confirmation token of a preview with the same arguments, at most 10 minutes old: call it without `{CONFIRM}` for one",
                        route.field
                    ));
                }
            }
        }
        // a failed call may be confirmed again
        let release = |claimed: &Option<String>| {
            if let Some(token) = claimed {
                self.mcp_confirmed.release(token);
            }
        };
        if let Some(k) = args.keys().find(|k| !route.args.iter().any(|(n, _)| n == *k)) {
            release(&claimed);
            return failed(format!("unknown argument `{k}`"));
        }
        let query =
            route.operation_hiding(self.schema.registry(), &self.keys, config.relation_depth, &args, &self.ai_hide);
        let request =
            async_graphql::Request::new(query).variables(async_graphql::Variables::from_json(Json::Object(args)));
        let response = self.execute(self.session_via(ctx, "mcp"), request).await;
        let data = response.data.into_json().unwrap_or(Json::Null);
        let value = data.get(&route.field).cloned().unwrap_or(Json::Null);
        let errors: Vec<String> = response.errors.iter().map(|e| e.message.clone()).collect();
        if !errors.is_empty() && value.is_null() {
            release(&claimed);
            return failed(errors.join("\n"));
        }
        let mut text = serde_json::to_string(&value).unwrap_or_default();
        if !errors.is_empty() {
            text.push_str(&format!("\n\nSome fields could not be read: {}", errors.join("; ")));
        }
        let result = json!({
            "content": [{ "type": "text", "text": text }],
            "structuredContent": { "result": value },
            "isError": false,
        });
        (result, "done", None)
    }

    fn mcp_secret(&self, config: &McpConfig) -> String {
        config.confirm_secret.clone().unwrap_or_else(|| self.mcp_secret.clone())
    }

    /// Different for every preview of this instance.
    fn nonce(&self) -> String {
        static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        format!("{}{:x}", self.inner.instance, COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    /// MCP clients are programs, which send no `Origin`. A browser page may
    /// call only from a listed origin: comparing with `Host` would not stop
    /// DNS rebinding (a page whose name points at a local server has the
    /// same host as the origin), and `*` lets every site in.
    fn origin_allowed(&self, config: &McpConfig, request: &HttpRequest) -> bool {
        let Some(origin) = request.header("origin") else { return true };
        let cors = self.http.cors.as_ref().map(|c| c.origins.as_slice()).unwrap_or_default();
        config.allowed_origins.iter().chain(cors).any(|o| o == origin)
    }
}

/// Reads the protocol version and checks the request headers against the body.
fn check<'a>(request: &HttpRequest, method: &'a str, params: Map<String, Json>) -> Result<Call<'a>, Fail> {
    let version = params.get("_meta").and_then(|m| m.get(VERSION_KEY)).and_then(Json::as_str).map(str::to_owned);
    let Some(version) = version else {
        return Ok(Call { method, params, modern: false });
    };
    let mismatch = |what: &str| Fail::new(400, -32020, format!("Header mismatch: {what}"));
    if request.header("mcp-protocol-version") != Some(version.as_str()) {
        return Err(mismatch("MCP-Protocol-Version does not match the request's protocol version"));
    }
    if !MODERN.contains(&version.as_str()) {
        let mut fail = Fail::new(400, -32022, "Unsupported protocol version");
        fail.data = Some(json!({ "supported": MODERN.iter().chain(LEGACY).collect::<Vec<_>>(), "requested": version }));
        return Err(fail);
    }
    if request.header("mcp-method") != Some(method) {
        return Err(mismatch("Mcp-Method does not match the method"));
    }
    let named = match method {
        "tools/call" => params.get("name"),
        "resources/read" => params.get("uri"),
        _ => None,
    };
    if let Some(name) = named.map(|n| n.as_str())
        && request.header("mcp-name").map(decode_header).as_deref() != name
    {
        return Err(mismatch("Mcp-Name does not match the request"));
    }
    Ok(Call { method, params, modern: true })
}

/// Decodes the `=?base64?...?=` form of MCP header values.
fn decode_header(value: &str) -> String {
    let Some(encoded) = value.strip_prefix("=?base64?").and_then(|v| v.strip_suffix("?=")) else {
        return value.to_owned();
    };
    base64_decode(encoded).and_then(|b| String::from_utf8(b).ok()).unwrap_or_default()
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in input.bytes().filter(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/// A secret of this instance, for confirmation tokens. On wasm the host
/// passes one (`confirmSecret`): there is no random source here.
pub(crate) fn default_secret() -> String {
    #[cfg(not(target_arch = "wasm32"))]
    {
        uuid::Uuid::new_v4().to_string()
    }
    #[cfg(target_arch = "wasm32")]
    {
        String::new()
    }
}

/// How long a confirmation token works.
const CONFIRM_MS: f64 = 10.0 * 60.0 * 1000.0;

/// Confirmation tokens in use or used, until they expire.
#[derive(Default)]
pub(crate) struct Used(std::sync::Mutex<std::collections::HashMap<String, f64>>);

impl Used {
    /// Claims `token` (valid until `expires`); false when it was claimed.
    pub(crate) fn claim(&self, token: &str, expires: f64, now: f64) -> bool {
        let mut used = self.0.lock().unwrap();
        used.retain(|_, until| *until > now);
        if used.contains_key(token) {
            return false;
        }
        used.insert(token.to_owned(), expires);
        true
    }

    /// Gives a claimed token back, e.g. when its call failed.
    pub(crate) fn release(&self, token: &str) {
        self.0.lock().unwrap().remove(token);
    }
}

/// The argument a confirmed tool runs with.
const CONFIRM: &str = "confirm";

/// What a confirmed tool would do, instead of doing it.
fn preview(route: &Route, args: &Map<String, Json>, token: &str) -> Json {
    let text = format!(
        "Nothing happened yet. `{}` would run with {}. Show this to the user, and once they agree call the tool again with the same arguments and `\"confirm\": \"{token}\"`.",
        route.field,
        Json::Object(args.clone())
    );
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": { "preview": true, "tool": route.field, "arguments": args, "confirm": token },
        "isError": false,
    })
}

fn args_without_confirm(args: &Map<String, Json>) -> Map<String, Json> {
    let mut args = args.clone();
    args.remove(CONFIRM);
    args
}

/// JSON with object keys sorted, so equal arguments sign alike.
fn canonical(value: &Json) -> String {
    match value {
        Json::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> =
                keys.into_iter().map(|k| format!("{}:{}", Json::String(k.clone()), canonical(&map[k]))).collect();
            format!("{{{}}}", parts.join(","))
        }
        Json::Array(items) => format!("[{}]", items.iter().map(canonical).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

/// The token confirming `tool` with `args` until `expires`
/// (`<expires>.<nonce>.<hmac>`): only a preview can hand it out. It shows
/// the agent saw the preview; whether a person agreed is up to the agent
/// and its client.
fn confirm_token(secret: &str, tool: &str, args: &Map<String, Json>, expires: f64, nonce: &str) -> String {
    format!("{expires:.0}.{nonce}.{}", sign(secret, tool, args, &format!("{expires:.0}"), nonce))
}

fn sign(secret: &str, tool: &str, args: &Map<String, Json>, expires: &str, nonce: &str) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<sha2::Sha256> as hmac::KeyInit>::new_from_slice(secret.as_bytes()).expect("any key length");
    for part in [tool, &canonical(&Json::Object(args.clone())), expires, nonce] {
        mac.update(part.as_bytes());
        mac.update(&[0]);
    }
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `token` confirms `tool` with `args` now.
fn valid_token(secret: &str, tool: &str, args: &Map<String, Json>, token: &str, now: f64) -> bool {
    let mut parts = token.splitn(3, '.');
    let (Some(expires), Some(nonce), Some(mac)) = (parts.next(), parts.next(), parts.next()) else { return false };
    let Ok(until) = expires.parse::<f64>() else { return false };
    // a host without a clock reads 0: tokens then don't expire
    (now == 0.0 || until > now) && sign(secret, tool, args, expires, nonce) == mac
}

fn tool_error(message: &str) -> Json {
    json!({ "content": [{ "type": "text", "text": message }], "isError": true })
}

/// Marks the request's span failed and answers the error.
fn failed(span: &tracing::Span, id: &Json, fail: Fail) -> HttpResponse {
    span.record("rpc.response.status_code", fail.code);
    crate::telemetry::fail(span, &fail.message);
    rpc_error(id, fail)
}

fn rpc_error(id: &Json, fail: Fail) -> HttpResponse {
    let mut error = json!({ "code": fail.code, "message": fail.message });
    if let Some(data) = fail.data {
        error["data"] = data;
    }
    json_rpc(fail.status, json!({ "jsonrpc": "2.0", "id": id, "error": error }))
}

fn json_rpc(status: u16, body: Json) -> HttpResponse {
    HttpResponse::new(status, "application/json", body.to_string())
}

/// Resources one `subscriptions/listen` request may follow.
const MAX_LISTENED: usize = 100;

/// The scheme of resource URIs.
const SCHEME: &str = "rumble://";

impl Engine {
    /// Single-row queries (with keys in their path), offered as resources.
    fn resource_routes(&self) -> impl Iterator<Item = &Route> {
        self.routes
            .iter()
            .filter(|r| r.kind == Kind::Query && !r.path_args.is_empty() && !self.ai_hide.types.contains(named(&r.ty)))
    }

    fn resource_templates(&self) -> Vec<Json> {
        self.resource_routes()
            .map(|r| {
                let keys: Vec<String> = r.path_args.iter().map(|a| format!("{{{a}}}")).collect();
                json!({
                    "uriTemplate": format!("{SCHEME}{}/{}", r.field, keys.join("/")),
                    "name": r.field,
                    "description": r.description.clone().unwrap_or_else(|| format!("One `{}` as JSON.", named(&r.ty))),
                    "mimeType": "application/json",
                })
            })
            .collect()
    }

    /// The route and arguments a resource URI names.
    fn resource(&self, uri: &str) -> Option<(&Route, Map<String, Json>)> {
        let mut parts = uri.strip_prefix(SCHEME)?.split('/');
        let field = parts.next()?;
        let route = self.resource_routes().find(|r| r.field == field)?;
        let values: Vec<String> = parts.map(crate::http::decode).collect();
        if values.len() != route.path_args.len() {
            return None;
        }
        let args = route.path_args.iter().cloned().zip(values.into_iter().map(Json::String)).collect();
        Some((route, args))
    }

    async fn read_resource(
        &self,
        config: &McpConfig,
        params: &Map<String, Json>,
        ctx: impl std::future::Future<Output = Result<Ctx, Error>>,
    ) -> Result<Json, Fail> {
        let uri = params.get("uri").and_then(Json::as_str).unwrap_or("");
        let not_found = || Fail::new(200, -32602, format!("Resource not found: {uri}"));
        let (route, args) = self.resource(uri).ok_or_else(not_found)?;
        let ctx = self.mcp_context(ctx).await?;
        let query =
            route.operation_hiding(self.schema.registry(), &self.keys, config.relation_depth, &args, &self.ai_hide);
        let request =
            async_graphql::Request::new(query).variables(async_graphql::Variables::from_json(Json::Object(args)));
        let response = self.execute(self.session_via(ctx, "mcp"), request).await;
        let data = response.data.into_json().unwrap_or(Json::Null);
        let value = data.get(&route.field).cloned().unwrap_or(Json::Null);
        if value.is_null() {
            return Err(not_found());
        }
        Ok(json!({
            "contents": [{ "uri": uri, "mimeType": "application/json", "text": value.to_string() }],
            "ttlMs": 0,
            "cacheScope": "private",
        }))
    }

    async fn mcp_context(&self, ctx: impl std::future::Future<Output = Result<Ctx, Error>>) -> Result<Ctx, Fail> {
        ctx.await.map_err(|e| {
            let (status, message) = self.context_failure(&e);
            Fail::new(status, -32000, message)
        })
    }

    /// `subscriptions/listen`: acknowledges the resources it can follow,
    /// then streams `notifications/resources/updated` for each change, as
    /// server-sent events, until the client goes away or the query subscriptions
    /// end (e.g. at the subscription lifetime).
    async fn listen(
        &self,
        config: &McpConfig,
        id: &Json,
        params: &Map<String, Json>,
        ctx: impl std::future::Future<Output = Result<Ctx, Error>>,
    ) -> Result<HttpResponse, Fail> {
        use futures_util::StreamExt;
        let asked: Vec<String> = params
            .get("notifications")
            .and_then(|n| n.get("resourceSubscriptions"))
            .and_then(Json::as_array)
            .map(|uris| uris.iter().filter_map(|u| u.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        if asked.len() > MAX_LISTENED {
            return Err(Fail::new(
                400,
                -32602,
                format!("listen to at most {MAX_LISTENED} resources per request (each is a query subscription)"),
            ));
        }
        let followed: Vec<String> = asked.into_iter().filter(|u| self.resource(u).is_some()).collect();
        let ctx = self.mcp_context(ctx).await?;
        let tag = json!({ "io.modelcontextprotocol/subscriptionId": id });
        let ack = json!({ "jsonrpc": "2.0", "method": "notifications/subscriptions/acknowledged",
            "params": { "notifications": { "resourceSubscriptions": followed }, "_meta": tag } });
        let updates = followed.into_iter().map(|uri| {
            let (route, args) = self.resource(&uri).expect("checked above");
            let query =
                route.operation_hiding(self.schema.registry(), &self.keys, config.relation_depth, &args, &self.ai_hide);
            let query = query.replacen("query", "subscription", 1);
            let request =
                async_graphql::Request::new(query).variables(async_graphql::Variables::from_json(Json::Object(args)));
            let tag = tag.clone();
            // the first result is the row as it is now: only later ones are updates
            self.execute_stream(self.session_via(ctx.clone(), "mcp"), request).skip(1).map(move |_| {
                json!({ "jsonrpc": "2.0", "method": "notifications/resources/updated",
                    "params": { "uri": uri, "_meta": tag } })
            })
        });
        let closed = json!({ "jsonrpc": "2.0", "id": id, "result": { "resultType": "complete", "_meta": tag } });
        let events = futures_util::stream::once(async move { ack })
            .chain(futures_util::stream::select_all(updates))
            .chain(futures_util::stream::once(async move { closed }))
            .map(|message| format!("data: {message}\n\n").into_bytes());
        Ok(HttpResponse {
            status: 200,
            headers: vec![
                ("content-type".into(), "text/event-stream; charset=utf-8".into()),
                ("cache-control".into(), "no-cache".into()),
                ("x-accel-buffering".into(), "no".into()),
            ],
            body: crate::http::Body::Stream(events.boxed()),
        })
    }
}
