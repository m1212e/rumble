//! MCP (Model Context Protocol) over Streamable HTTP: the API as tools for
//! AI agents, generated from the schema like the REST routes.
//!
//! - Every root query field is a tool (`posts`, `post`, `postsCount`, your
//!   own query fields); mutation fields with [`McpConfig::mutations`], or
//!   one by one ([`crate::CustomField::mcp`]).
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
//!
//! The messages are the types of the official SDK ([`rmcp::model`]), so a
//! changed protocol shows up as a compile error or a failing test. The
//! transport is our own: the SDK's needs a tokio runtime, which wasm lacks.

use rmcp::model::{
    CacheScope, CallToolRequestMethod, CallToolRequestParams, CallToolResult, ConstString, ContentBlock,
    DiscoverRequestMethod, DiscoverResult, ErrorCode, ErrorData, Implementation, InitializeRequestParams,
    InitializeResult, InitializeResultMethod, ListResourceTemplatesRequestMethod, ListResourceTemplatesResult,
    ListResourcesRequestMethod, ListResourcesResult, ListToolsRequestMethod, ListToolsResult, MetaObject,
    NotificationMetaObject, PingRequestMethod, ProtocolVersion, ReadResourceRequestMethod, ReadResourceRequestParams,
    ReadResourceResult, RequestId, RequestMetaObject, ResourceContents, ResourceTemplate, ResourceUpdatedNotification,
    ResourceUpdatedNotificationParam, ResourcesCapability, ServerCapabilities, ServerJsonRpcMessage, ServerResult,
    SubscriptionFilter, SubscriptionsAcknowledgedNotification, SubscriptionsAcknowledgedNotificationParams,
    SubscriptionsListenRequestMethod, SubscriptionsListenRequestParams, SubscriptionsListenResult, Tool,
    ToolAnnotations, ToolsCapability,
};
use serde_json::{Map, Value as Json, json};

use crate::http::{HttpRequest, HttpResponse};
use crate::rest::{Kind, Route, named, named_schema, type_schema};
use crate::{Ctx, Engine, Error};

/// Protocol versions without the `initialize` handshake.
const MODERN: &[ProtocolVersion] = &[ProtocolVersion::V_2026_07_28];

/// Versions with the handshake, newest first.
const LEGACY: &[ProtocolVersion] =
    &[ProtocolVersion::V_2025_11_25, ProtocolVersion::V_2025_06_18, ProtocolVersion::V_2025_03_26];

/// How long clients may keep the lists of tools and resources.
const LIST_TTL_MS: u64 = 60_000;

/// A request without a valid caller.
const CONTEXT_FAILED: ErrorCode = ErrorCode(-32000);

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
}

/// One tool call over MCP, for an audit log (see `onMcpCall`, in Rust
/// `Builder::on_mcp_call`).
#[derive(Clone, Debug, serde::Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
pub struct McpCall {
    /// The tool, i.e. the root field.
    pub tool: String,

    /// The arguments as the agent sent them.
    #[cfg_attr(feature = "ts", tsify(type = "unknown"))]
    pub arguments: Json,

    /// `done` or `failed`.
    #[cfg_attr(feature = "ts", tsify(type = "\"done\" | \"failed\""))]
    pub outcome: &'static str,

    /// What failed, for `failed`.
    #[cfg_attr(feature = "ts", tsify(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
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
    error: ErrorData,
}

impl Fail {
    fn new(status: u16, code: ErrorCode, message: impl Into<String>) -> Self {
        Self { status, error: ErrorData::new(code, message.into(), None) }
    }
}

/// How a request speaks the protocol.
struct Call<'a> {
    method: &'a str,
    params: Map<String, Json>,

    /// Protocol 2026-07-28 or later: every result names the server.
    modern: bool,
}

impl Call<'_> {
    /// The parameters as the method's type.
    fn params<T: serde::de::DeserializeOwned>(&self) -> Result<T, Fail> {
        serde_json::from_value(Json::Object(self.params.clone()))
            .map_err(|e| Fail::new(200, ErrorCode::INVALID_PARAMS, format!("invalid params: {e}")))
    }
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
            return rpc_error(None, Fail::new(403, ErrorCode::INVALID_REQUEST, "origin not allowed"));
        }

        if !request.method.eq_ignore_ascii_case("POST") {
            let mut res = HttpResponse::new(405, "text/plain; charset=utf-8", "use POST");
            res.headers.push(("allow".into(), "POST".into()));
            return res;
        }

        let Ok(Json::Object(body)) = serde_json::from_slice::<Json>(&request.body) else {
            return rpc_error(
                None,
                Fail::new(400, ErrorCode::PARSE_ERROR, "send one JSON-RPC message as a JSON object"),
            );
        };

        let Some(id) = body.get("id") else {
            // a notification: nothing to answer
            return HttpResponse::new(202, "text/plain; charset=utf-8", "");
        };

        let Ok(id) = <RequestId as serde::Deserialize>::deserialize(id) else {
            return rpc_error(None, Fail::new(400, ErrorCode::INVALID_REQUEST, "`id` is a string or an integer"));
        };

        let method = body.get("method").and_then(Json::as_str).unwrap_or("");
        let params = match body.get("params") {
            // null counts as left out
            Some(Json::Object(p)) => p.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect(),
            _ => Map::new(),
        };

        let call = match check(request, method, params) {
            Ok(call) => call,
            Err(fail) => return rpc_error(Some(id), fail),
        };

        let span = self.mcp_span(&call, &id);
        if call.method == SubscriptionsListenRequestMethod::VALUE && call.modern {
            let listened =
                tracing::Instrument::instrument(self.listen(config, &id, &call, ctx), span.clone()).await;

            return match listened {
                Ok(res) => res,
                Err(fail) => failed(&span, id, fail),
            };
        }

        match tracing::Instrument::instrument(self.dispatch(config, &call, ctx), span.clone()).await {
            Ok(mut result) => {
                if call.modern {
                    name_server(&mut result, config);
                } else {
                    result.strip_result_type_for_legacy_peer();
                }

                json_rpc(200, &ServerJsonRpcMessage::response(result, id))
            }
            Err(fail) => failed(&span, id, fail),
        }
    }

    /// The span of one MCP request (OpenTelemetry's MCP conventions), named
    /// after the method and its target, e.g. `tools/call users`.
    fn mcp_span(&self, call: &Call<'_>, id: &RequestId) -> tracing::Span {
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
            CallToolRequestMethod::VALUE => call.params.get("name").and_then(Json::as_str).inspect(|n| {
                span.record("gen_ai.tool.name", n);
            }),
            ReadResourceRequestMethod::VALUE => call.params.get("uri").and_then(Json::as_str).inspect(|u| {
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
    ) -> Result<ServerResult, Fail> {
        // updates of resources stream over `subscriptions/listen`, new in 2026-07-28
        let mut resources = ResourcesCapability::default();
        resources.subscribe = Some(call.modern);
        resources.list_changed = Some(false);

        let mut tools = ToolsCapability::default();
        tools.list_changed = Some(false);

        let mut capabilities = ServerCapabilities::default();
        capabilities.resources = Some(resources);
        capabilities.tools = Some(tools);

        Ok(match call.method {
            // 2026-07-28 has no handshake and no ping
            InitializeResultMethod::VALUE if !call.modern => {
                let asked = call.params::<InitializeRequestParams>()?.protocol_version;
                let version = if LEGACY.contains(&asked) { asked } else { LEGACY[0].clone() };
                let mut result = InitializeResult::new(capabilities)
                    .with_protocol_version(version)
                    .with_server_info(implementation(config));

                result.instructions = config.instructions.clone();
                result.into()
            }
            PingRequestMethod::VALUE if !call.modern => ServerResult::empty(()),
            DiscoverRequestMethod::VALUE => {
                let mut result = DiscoverResult::new(supported_versions(), capabilities)
                    .with_ttl_ms(LIST_TTL_MS)
                    .with_cache_scope(CacheScope::Public);

                result.instructions = config.instructions.clone();
                result.into()
            }
            ListToolsRequestMethod::VALUE => ListToolsResult::with_all_items(self.mcp_tools(config))
                .with_ttl_ms(LIST_TTL_MS)
                .with_cache_scope(CacheScope::Public)
                .into(),
            CallToolRequestMethod::VALUE => self.call_tool(config, call.params()?, ctx).await?.into(),
            ListResourcesRequestMethod::VALUE => ListResourcesResult::default()
                .with_ttl_ms(LIST_TTL_MS)
                .with_cache_scope(CacheScope::Public)
                .into(),
            ListResourceTemplatesRequestMethod::VALUE => {
                ListResourceTemplatesResult::with_all_items(self.resource_templates())
                    .with_ttl_ms(LIST_TTL_MS)
                    .with_cache_scope(CacheScope::Public)
                    .into()
            }
            ReadResourceRequestMethod::VALUE => self.read_resource(config, call.params()?, ctx).await?.into(),
            other => {
                let status = if call.modern { 404 } else { 200 };
                return Err(Fail::new(status, ErrorCode::METHOD_NOT_FOUND, format!("unknown method `{other}`")));
            }
        })
    }

    /// The routes offered as tools.
    fn tool_routes<'a>(&'a self, config: &'a McpConfig) -> impl Iterator<Item = &'a Route> {
        self.routes.iter().filter(move |r| match r.kind {
            Kind::Query => true,
            Kind::Mutation => config.mutations || self.mcp_tools.contains(&r.field),
            Kind::Subscription => false,
        } && !self.ai_hide.types.contains(named(&r.ty))
            && !(r.kind == Kind::Query && self.ai_hide.counts.contains(&r.field)))
    }

    fn mcp_tools(&self, config: &McpConfig) -> Vec<Tool> {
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

                let mut input = json!({ "type": "object", "properties": props, "required": required });
                if !defs.is_empty() {
                    input["$defs"] = Json::Object(defs);
                }

                // the OpenAPI helpers point at components; tools carry $defs
                let input: Map<String, Json> = serde_json::from_str(&input.to_string().replace("#/components/schemas/", "#/$defs/"))
                    .unwrap_or_default();

                let query = r.kind == Kind::Query;
                let description = r.description.clone().unwrap_or_else(|| {
                    format!("{} `{}`, returning {}.", if query { "Reads" } else { "Runs the mutation" }, r.field, r.ty)
                });

                // clients may ask the user before they run a destructive one
                let annotations =
                    ToolAnnotations::new().read_only(query).idempotent(query).destructive(!query).open_world(false);

                Tool::new(r.field.clone(), description, input).with_annotations(annotations)
            })
            .collect()
    }

    async fn call_tool(
        &self,
        config: &McpConfig,
        params: CallToolRequestParams,
        ctx: impl std::future::Future<Output = Result<Ctx, Error>>,
    ) -> Result<CallToolResult, Fail> {
        let name = &params.name;
        let Some(route) = self.tool_routes(config).find(|r| r.field == *name) else {
            return Err(Fail::new(200, ErrorCode::INVALID_PARAMS, format!("unknown tool `{name}`")));
        };

        let ctx = self.mcp_context(ctx).await?;
        let sent = params.arguments.clone().map_or(Json::Null, Json::Object);
        let args = params.arguments.unwrap_or_default();
        let (result, outcome, error) = self.run_tool(config, route, args, ctx.clone()).await;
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
        args: Map<String, Json>,
        ctx: Ctx,
    ) -> (CallToolResult, &'static str, Option<String>) {
        let failed = |message: String| (CallToolResult::error(vec![ContentBlock::text(message.clone())]), "failed", Some(message));
        if let Some(k) = args.keys().find(|k| !route.args.iter().any(|(n, _)| n == *k)) {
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
            return failed(errors.join("\n"));
        }

        let mut text = serde_json::to_string(&value).unwrap_or_default();
        if !errors.is_empty() {
            text.push_str(&format!("\n\nSome fields could not be read: {}", errors.join("; ")));
        }

        let mut result = CallToolResult::structured(json!({ "result": value }));
        result.content = vec![ContentBlock::text(text)];
        (result, "done", None)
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
    let meta = params.get("_meta").and_then(|m| <RequestMetaObject as serde::Deserialize>::deserialize(m).ok());
    let Some(version) = meta.and_then(|m| m.protocol_version()) else {
        return Ok(Call { method, params, modern: false });
    };

    let mismatch = |what: &str| Fail::new(400, ErrorCode::HEADER_MISMATCH, format!("Header mismatch: {what}"));
    if request.header("mcp-protocol-version") != Some(version.as_str()) {
        return Err(mismatch("MCP-Protocol-Version does not match the request's protocol version"));
    }

    if !MODERN.contains(&version) {
        let mut fail = Fail::new(400, ErrorCode::UNSUPPORTED_PROTOCOL_VERSION, "Unsupported protocol version");
        fail.error.data = Some(json!({ "supported": supported_versions(), "requested": version }));
        return Err(fail);
    }

    if request.header("mcp-method") != Some(method) {
        return Err(mismatch("Mcp-Method does not match the method"));
    }

    let named = match method {
        CallToolRequestMethod::VALUE => params.get("name"),
        ReadResourceRequestMethod::VALUE => params.get("uri"),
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

fn supported_versions() -> Vec<ProtocolVersion> {
    MODERN.iter().chain(LEGACY).cloned().collect()
}

fn implementation(config: &McpConfig) -> Implementation {
    Implementation::new(&config.name, &config.version)
}

/// Names the server in the result's `_meta`, as every 2026-07-28 result does.
fn name_server(result: &mut ServerResult, config: &McpConfig) {
    let server = implementation(config);
    // the SDK writes the key only through its discovery result
    let meta = |server| DiscoverResult::new(Vec::new(), ServerCapabilities::default()).with_server_info(server).meta;
    let slot: &mut Option<MetaObject> = match result {
        ServerResult::DiscoverResult(r) => &mut r.meta,
        ServerResult::ListToolsResult(r) => &mut r.meta,
        ServerResult::CallToolResult(r) => &mut r.meta,
        ServerResult::ListResourcesResult(r) => &mut r.meta,
        ServerResult::ListResourceTemplatesResult(r) => &mut r.meta,
        ServerResult::ReadResourceResult(r) => &mut r.meta,
        _ => return,
    };

    *slot = meta(server);
}

/// Marks the request's span failed and answers the error.
fn failed(span: &tracing::Span, id: RequestId, fail: Fail) -> HttpResponse {
    span.record("rpc.response.status_code", fail.error.code.0);
    crate::telemetry::fail(span, &fail.error.message);
    rpc_error(Some(id), fail)
}

fn rpc_error(id: Option<RequestId>, fail: Fail) -> HttpResponse {
    json_rpc(fail.status, &ServerJsonRpcMessage::error(fail.error, id))
}

fn json_rpc(status: u16, message: &ServerJsonRpcMessage) -> HttpResponse {
    HttpResponse::new(status, "application/json", to_json(message))
}

fn to_json(message: &ServerJsonRpcMessage) -> String {
    serde_json::to_string(message).expect("messages are plain JSON")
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

    fn resource_templates(&self) -> Vec<ResourceTemplate> {
        self.resource_routes()
            .map(|r| {
                let keys: Vec<String> = r.path_args.iter().map(|a| format!("{{{a}}}")).collect();
                let description = r.description.clone().unwrap_or_else(|| format!("One `{}` as JSON.", named(&r.ty)));

                ResourceTemplate::new(format!("{SCHEME}{}/{}", r.field, keys.join("/")), &r.field)
                    .with_description(description)
                    .with_mime_type("application/json")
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
        params: ReadResourceRequestParams,
        ctx: impl std::future::Future<Output = Result<Ctx, Error>>,
    ) -> Result<ReadResourceResult, Fail> {
        let uri = params.uri.as_str();
        let not_found = || Fail::new(200, ErrorCode::INVALID_PARAMS, format!("Resource not found: {uri}"));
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

        let contents = ResourceContents::text(value.to_string(), uri).with_mime_type("application/json");
        Ok(ReadResourceResult::new(vec![contents]).with_ttl_ms(0).with_cache_scope(CacheScope::Private))
    }

    async fn mcp_context(&self, ctx: impl std::future::Future<Output = Result<Ctx, Error>>) -> Result<Ctx, Fail> {
        ctx.await.map_err(|e| {
            let (status, message) = self.context_failure(&e);
            Fail::new(status, CONTEXT_FAILED, message)
        })
    }

    /// `subscriptions/listen`: acknowledges the resources it can follow,
    /// then streams `notifications/resources/updated` for each change, as
    /// server-sent events, until the client goes away or the query subscriptions
    /// end (e.g. at the subscription lifetime).
    async fn listen(
        &self,
        config: &McpConfig,
        id: &RequestId,
        call: &Call<'_>,
        ctx: impl std::future::Future<Output = Result<Ctx, Error>>,
    ) -> Result<HttpResponse, Fail> {
        use futures_util::StreamExt;

        let asked = call.params::<SubscriptionsListenRequestParams>()?.notifications.resource_subscriptions;
        let asked = asked.unwrap_or_default();
        if asked.len() > MAX_LISTENED {
            return Err(Fail::new(
                400,
                ErrorCode::INVALID_PARAMS,
                format!("listen to at most {MAX_LISTENED} resources per request (each is a query subscription)"),
            ));
        }

        let followed: Vec<String> = asked.into_iter().filter(|u| self.resource(u).is_some()).collect();
        let ctx = self.mcp_context(ctx).await?;
        let mut tag = NotificationMetaObject::new();
        tag.set_subscription_id(id.clone());

        let mut accepted = SubscriptionFilter::new();
        accepted.resource_subscriptions = Some(followed.clone());

        let ack = SubscriptionsAcknowledgedNotificationParams::new(accepted).with_meta(tag.clone());
        let ack = ServerJsonRpcMessage::notification(SubscriptionsAcknowledgedNotification::new(ack).into());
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
                let mut updated = ResourceUpdatedNotificationParam::new(&uri);
                updated.meta = Some(tag.clone());
                ServerJsonRpcMessage::notification(ResourceUpdatedNotification::new(updated).into())
            })
        });

        let closed = ServerJsonRpcMessage::response(SubscriptionsListenResult::complete(id.clone()).into(), id.clone());
        let events = futures_util::stream::once(async move { ack })
            .chain(futures_util::stream::select_all(updates))
            .chain(futures_util::stream::once(async move { closed }))
            .map(|message| format!("data: {}\n\n", to_json(&message)).into_bytes());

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

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails when a new `rmcp` knows a protocol version this endpoint does
    /// not: support it, then add it to `MODERN`.
    #[test]
    fn speaks_every_version_of_the_sdk() {
        let mut spoken = supported_versions();
        spoken.reverse();

        // 2024-11-05 has another transport (HTTP with SSE)
        let known: Vec<_> =
            ProtocolVersion::KNOWN_VERSIONS.iter().filter(|v| **v != ProtocolVersion::V_2024_11_05).cloned().collect();

        assert_eq!(spoken, known);
        assert_eq!(MODERN[0], ProtocolVersion::LATEST);
        assert_eq!(LEGACY[0], ProtocolVersion::LATEST_WITH_INITIALIZE);
    }
}
