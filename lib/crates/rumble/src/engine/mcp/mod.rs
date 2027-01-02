//! MCP (Model Context Protocol) over Streamable HTTP: the API as tools for
//! AI agents, generated from the schema like the REST routes.
//!
//! - Every root query field is a tool (`posts`, `post`, `postsCount`, your
//!   own query fields); mutation fields with [`McpConfig::mutations`], or
//!   one by one ([`crate::engine::CustomField::mcp`]).
//! - Tool arguments are the field's arguments, as JSON Schema. A call runs
//!   the field through the normal engine with the caller's context, so
//!   abilities, masks and app filters apply. Related rows come in full for
//!   [`McpConfig::relation_depth`] levels, then as their keys.
//! - Callers over MCP are AI callers: what is hidden from AI
//!   ([`crate::engine::Registry::hide_from_ai`]) is not shown, and tools and fields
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

mod config;
mod oauth;
mod protocol;
mod resources;
mod tools;

use std::sync::Arc;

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
use crate::engine::http::{HttpRequest, HttpResponse};
use crate::engine::rest::View;
use crate::engine::session::Refresh;
use crate::engine::{Ctx, Engine, telemetry};

pub use self::config::McpConfig;
pub use self::oauth::McpOAuth;
#[cfg(all(feature = "runtime-schema", feature = "tower"))]
pub(crate) use self::resources::field_of_resource;

/// How long clients may keep the lists of tools and resources.
const LIST_TTL_MS: u64 = 60_000;

/// A request without a valid caller.
const CONTEXT_FAILED: ErrorCode = ErrorCode(-32000);

/// One tool call over MCP, for an audit log (see
/// [`crate::engine::Builder::on_mcp_call`]).
#[derive(Clone, Debug)]
pub struct McpCall {
    /// The tool: the root field, or `<field>Mutation` for a mutation called
    /// like a query.
    pub tool: String,

    /// The arguments as the agent sent them.
    pub arguments: Json,

    /// What failed, if the call did.
    pub error: Option<String>,
}

/// Sees every MCP tool call with the caller's context.
pub type McpCallHook = Arc<dyn Fn(McpCall, &Ctx) + Send + Sync>;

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
            rumble.instance = self.shared.instance.as_str(),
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
        self.view(config.relation_depth, Some(&self.api.hidden_from_ai))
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
