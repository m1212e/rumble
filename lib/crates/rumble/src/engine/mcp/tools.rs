//! Root fields as tools.

use async_graphql::parser::types::OperationType;
use async_graphql::registry::MetaTypeName;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ErrorCode, Tool, ToolAnnotations};
use serde_json::{Map, Value as Json, json};

use super::protocol::Fail;
use super::{McpCall, McpConfig};
use crate::engine::rest::{Route, View, named_schemas, type_schema};
use crate::engine::session::{Refresh, Transport};
use crate::engine::types::TypedName;
use crate::engine::{Ctx, Engine};

impl Engine {
    /// The routes offered as tools.
    fn tool_routes<'a>(&'a self, config: &'a McpConfig) -> impl Iterator<Item = &'a Route> {
        self.api.routes.iter().filter(move |r| match r.kind {
            OperationType::Query => true,
            OperationType::Mutation => config.mutations || r.mcp,
            OperationType::Subscription => false,
        } && !self.api.hidden_from_ai.types.contains(MetaTypeName::concrete_typename(&r.ty))
            && !(r.kind == OperationType::Query && self.api.hidden_from_ai.counts.contains(&r.field)))
    }

    pub(super) fn mcp_tools(&self, config: &McpConfig) -> Vec<Tool> {
        self.tool_routes(config).map(|route| tool(self.ai_view(config), route)).collect()
    }

    pub(super) async fn call_tool(
        &self,
        config: &McpConfig,
        params: CallToolRequestParams,
        context: Refresh,
    ) -> Result<CallToolResult, Fail> {
        let name = &params.name;
        let Some(route) = self.tool_routes(config).find(|r| r.name == *name) else {
            return Err(Fail::new(200, ErrorCode::INVALID_PARAMS, format!("unknown tool `{name}`")));
        };

        let ctx = self.mcp_context(&context).await?;
        let sent = params.arguments.clone().map_or(Json::Null, Json::Object);
        let args = params.arguments.unwrap_or_default();
        let (result, error) = self.run_tool(config, route, args, ctx.clone()).await;
        if let Some(hook) = &self.mcp_call_hook {
            hook(McpCall { tool: route.name.clone(), arguments: sent, error }, &ctx);
        }

        Ok(result)
    }

    /// A tool's result and what failed.
    async fn run_tool(
        &self,
        config: &McpConfig,
        route: &Route,
        args: Map<String, Json>,
        ctx: Ctx,
    ) -> (CallToolResult, Option<String>) {
        let failed =
            |message: String| (CallToolResult::error(vec![ContentBlock::text(message.clone())]), Some(message));

        if let Some(k) = args.keys().find(|k| route.argument(k).is_none()) {
            return failed(format!("unknown argument `{k}`"));
        }

        let (value, errors) =
            self.read_route(route, self.ai_view(config), args, self.session_via(ctx, Transport::Mcp)).await;
        let errors: Vec<String> = errors.iter().map(|e| e.message.clone()).collect();
        if !errors.is_empty() && value.is_null() {
            return failed(errors.join("\n"));
        }

        let mut text = serde_json::to_string(&value).unwrap_or_default();
        if !errors.is_empty() {
            text.push_str(&format!("\n\nSome fields could not be read: {}", errors.join("; ")));
        }

        let mut result = CallToolResult::structured(json!({ "result": value }));
        result.content = vec![ContentBlock::text(text)];
        (result, None)
    }
}

fn tool(view: View<'_>, route: &Route) -> Tool {
    let query = route.kind == OperationType::Query;
    let description = route.description.clone().unwrap_or_else(|| {
        let does = if query { "Reads" } else { "Runs the mutation" };
        format!("{does} `{}`, returning {}.", route.field, route.ty)
    });

    // clients may ask the user before they run a destructive one
    let annotations = ToolAnnotations::new().read_only(query).idempotent(query).destructive(!query).open_world(false);
    Tool::new(route.name.clone(), description, input_schema(view, route)).with_annotations(annotations)
}

/// The arguments of a route as JSON Schema, without what is hidden from AI.
fn input_schema(view: View<'_>, route: &Route) -> Map<String, Json> {
    let mut used = Vec::new();
    let mut properties = Map::new();
    let mut required = Vec::new();
    for TypedName { name, ty, .. } in &route.args {
        properties.insert(name.clone(), type_schema(view, ty, &mut used));

        if ty.ends_with('!') {
            required.push(name);
        }
    }

    let mut input = json!({ "type": "object", "properties": properties, "required": required });
    let definitions = named_schemas(view, used);
    if !definitions.is_empty() {
        input["$defs"] = Json::Object(definitions);
    }

    // the schemas refer to the components of OpenAPI; a tool brings its own
    let input = input.to_string().replace("#/components/schemas/", "#/$defs/");
    serde_json::from_str(&input).unwrap_or_default()
}
