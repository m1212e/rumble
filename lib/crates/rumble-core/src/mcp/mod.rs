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

mod oauth;
mod protocol;
mod resources;
mod tools;

use std::sync::Arc;

use async_graphql::{Request, ServerError, Variables};
use rmcp::model::{
    CacheScope, CallToolRequestMethod, ConstString, DiscoverRequestMethod, DiscoverResult, ErrorCode,
    InitializeRequestParams, InitializeResult, InitializeResultMethod, ListResourceTemplatesRequestMethod,
    ListResourceTemplatesResult, ListResourcesRequestMethod, ListResourcesResult, ListToolsRequestMethod,
    ListToolsResult, PingRequestMethod, ReadResourceRequestMethod, RequestId, ResourcesCapability, ServerCapabilities,
    ServerJsonRpcMessage, ServerResult, SubscriptionsListenRequestMethod, ToolsCapability,
};
use serde::Deserialize;
use serde_json::{Map, Value as Json};
use tracing::{Instrument, Span};

use self::protocol::{
    Call, Fail, LEGACY, check, failed, implementation, json_rpc, name_server, rpc_error, supported_versions,
};
use crate::http::url::path;
use crate::http::{HttpRequest, HttpResponse};
use crate::rest::{Route, View};
use crate::session::Refresh;
use crate::{Ctx, Engine, telemetry};

pub use self::oauth::McpOAuth;

/// How long clients may keep the lists of tools and resources.
const LIST_TTL_MS: u64 = 60_000;

/// A request without a valid caller.
const CONTEXT_FAILED: ErrorCode = ErrorCode(-32000);

/// The MCP endpoint.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "typescript",
    derive(serde::Deserialize, serde::Serialize, tsify::Tsify),
    serde(rename_all = "camelCase", default)
)]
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
    #[cfg_attr(feature = "typescript", tsify(optional))]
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
    /// or mark its callers as AI (`ai_detect` in Rust, `isAI` in TypeScript),
    /// so what is hidden from AI stays hidden there.
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub oauth: Option<McpOAuth>,
}

/// One tool call over MCP, for an audit log (see
/// [`crate::Builder::on_mcp_call`]).
#[derive(Clone, Debug)]
pub struct McpCall {
    /// The tool, i.e. the root field.
    pub tool: String,

    /// The arguments as the agent sent them.
    pub arguments: Json,

    /// What failed, if the call did.
    pub error: Option<String>,
}

/// Sees every MCP tool call with the caller's context.
pub type McpCallHook = Arc<dyn Fn(McpCall, &Ctx) + Send + Sync>;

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

    /// Whether `url` addresses the endpoint.
    pub fn at(&self, url: &str) -> bool {
        path(url).trim_end_matches('/') == self.path.trim_end_matches('/')
    }
}

impl Engine {
    /// Answers a request to the MCP endpoint.
    pub(crate) async fn mcp(&self, config: &McpConfig, request: &HttpRequest, context: Refresh) -> HttpResponse {
        let Some(oauth) = &config.oauth else { return self.json_rpc(config, request, context).await };
        let response = if oauth::has_bearer(request) {
            self.json_rpc(config, request, context).await
        } else {
            HttpResponse::new(401, "application/json", r#"{"error":"sign in first"}"#)
        };

        oauth.challenged(response)
    }

    async fn json_rpc(&self, config: &McpConfig, request: &HttpRequest, context: Refresh) -> HttpResponse {
        if !self.origin_allowed(config, request) {
            return rpc_error(None, Fail::new(403, ErrorCode::INVALID_REQUEST, "origin not allowed"));
        }

        if !request.is("POST") {
            return HttpResponse::new(405, "text/plain; charset=utf-8", "use POST").with_header("allow", "POST");
        }

        let Ok(Json::Object(body)) = serde_json::from_slice::<Json>(&request.body) else {
            let message = "send one JSON-RPC message as a JSON object";
            return rpc_error(None, Fail::new(400, ErrorCode::PARSE_ERROR, message));
        };

        let Some(id) = body.get("id") else {
            // a notification: nothing to answer
            return HttpResponse::new(202, "text/plain; charset=utf-8", "");
        };

        let Ok(id) = RequestId::deserialize(id) else {
            return rpc_error(None, Fail::new(400, ErrorCode::INVALID_REQUEST, "`id` is a string or an integer"));
        };

        let method = body.get("method").and_then(Json::as_str).unwrap_or("");
        let params = match body.get("params") {
            // null counts as left out
            Some(Json::Object(p)) => {
                p.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect()
            }
            _ => Map::new(),
        };

        let call = match check(request, method, params) {
            Ok(call) => call,
            Err(fail) => return rpc_error(Some(id), fail),
        };

        let span = self.mcp_span(&call, &id);
        let answered = self.answer(config, &call, &id, context).instrument(span.clone()).await;
        answered.unwrap_or_else(|fail| failed(&span, id, fail))
    }

    async fn answer(
        &self,
        config: &McpConfig,
        call: &Call<'_>,
        id: &RequestId,
        context: Refresh,
    ) -> Result<HttpResponse, Fail> {
        if call.modern && call.method == SubscriptionsListenRequestMethod::VALUE {
            return self.listen(config, id, call, context).await;
        }

        let mut result = self.dispatch(config, call, context).await?;
        if call.modern {
            name_server(&mut result, config);
        } else {
            result.strip_result_type_for_legacy_peer();
        }

        Ok(json_rpc(200, &ServerJsonRpcMessage::response(result, id.clone())))
    }

    /// The span of one MCP request (OpenTelemetry's MCP conventions), named
    /// after the method and its target, e.g. `tools/call users`.
    fn mcp_span(&self, call: &Call<'_>, id: &RequestId) -> Span {
        use tracing::field::Empty;

        let span = telemetry::span!(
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

    async fn dispatch(&self, config: &McpConfig, call: &Call<'_>, context: Refresh) -> Result<ServerResult, Fail> {
        let capabilities = capabilities(call.modern);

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
            // the lists are the same for all callers, but only for callers
            // the context function lets in
            ListToolsRequestMethod::VALUE => {
                self.mcp_context(&context).await?;
                ListToolsResult::with_all_items(self.mcp_tools(config))
                    .with_ttl_ms(LIST_TTL_MS)
                    .with_cache_scope(CacheScope::Private)
                    .into()
            }
            CallToolRequestMethod::VALUE => self.call_tool(config, call.params()?, context).await?.into(),
            ListResourcesRequestMethod::VALUE => {
                ListResourcesResult::default().with_ttl_ms(LIST_TTL_MS).with_cache_scope(CacheScope::Public).into()
            }
            ListResourceTemplatesRequestMethod::VALUE => {
                self.mcp_context(&context).await?;
                ListResourceTemplatesResult::with_all_items(self.resource_templates())
                    .with_ttl_ms(LIST_TTL_MS)
                    .with_cache_scope(CacheScope::Private)
                    .into()
            }
            ReadResourceRequestMethod::VALUE => self.read_resource(config, call.params()?, context).await?.into(),
            other => {
                let status = if call.modern { 404 } else { 200 };
                return Err(Fail::new(status, ErrorCode::METHOD_NOT_FOUND, format!("unknown method `{other}`")));
            }
        })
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

    async fn mcp_context(&self, context: &Refresh) -> Result<Ctx, Fail> {
        context().await.map_err(|e| {
            let (status, message) = self.context_failure(&e);
            Fail::new(status, CONTEXT_FAILED, message)
        })
    }

    /// What tools and resources show of the schema: not what is hidden from AI.
    fn ai_view(&self, config: &McpConfig) -> View<'_> {
        View {
            registry: self.schema.registry(),
            scalars: &self.scalar_schemas,
            keys: &self.keys,
            relation_depth: config.relation_depth,
            hide: Some(&self.ai_hide),
        }
    }

    /// Runs the root field of a route: its value, and the errors.
    async fn read_route(
        &self,
        config: &McpConfig,
        route: &Route,
        args: Map<String, Json>,
        ctx: Ctx,
    ) -> (Json, Vec<ServerError>) {
        let query = route.operation(self.ai_view(config), &args);
        let request = Request::new(query).variables(Variables::from_json(Json::Object(args)));
        let response = self.execute(self.session_via(ctx, "mcp"), request).await;
        let mut data = response.data.into_json().unwrap_or(Json::Null);
        let value = data.get_mut(&route.field).map(Json::take).unwrap_or(Json::Null);
        (value, response.errors)
    }
}

fn capabilities(modern: bool) -> ServerCapabilities {
    let mut tools = ToolsCapability::default();
    tools.list_changed = Some(false);

    // updates of resources stream over `subscriptions/listen`, new in 2026-07-28
    let mut resources = ResourcesCapability::default();
    resources.subscribe = Some(modern);
    resources.list_changed = Some(false);

    let mut capabilities = ServerCapabilities::default();
    capabilities.tools = Some(tools);
    capabilities.resources = Some(resources);
    capabilities
}
