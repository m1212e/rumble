//! Rows as resources (`rumble://post/{id}`), read and followed by agents.

use async_graphql::parser::types::OperationType;
use async_graphql::registry::MetaTypeName;
use async_graphql::{Response, ServerError};
use futures_util::future::{BoxFuture, join_all};
use futures_util::stream::{self, BoxStream};
use futures_util::{FutureExt, StreamExt};
use rmcp::model::{
    CacheScope, ErrorCode, NotificationMetaObject, ReadResourceRequestParams, ReadResourceResult, RequestId,
    ResourceContents, ResourceTemplate, ResourceUpdatedNotification, ResourceUpdatedNotificationParam,
    ServerJsonRpcMessage, SubscriptionFilter, SubscriptionsAcknowledgedNotification,
    SubscriptionsAcknowledgedNotificationParams, SubscriptionsListenRequestParams, SubscriptionsListenResult,
};
use serde_json::{Map, Value as Json};

use super::McpConfig;
use super::protocol::{Call, Fail, to_json};
use crate::engine::graphql::code_of;
use crate::engine::http::HttpResponse;
use crate::engine::http::url::decode;
use crate::engine::rest::Route;
use crate::engine::session::{Refresh, Transport};
use crate::engine::{Ctx, Engine};

/// Resources one `subscriptions/listen` request may follow.
const MAX_LISTENED: usize = 100;

/// The scheme of resource URIs.
const SCHEME: &str = "rumble://";

/// The field that a resource URI names, whether there is one or not.
#[cfg(all(feature = "runtime-schema", feature = "tower"))]
pub(crate) fn field_of_resource(uri: &str) -> Option<&str> {
    Some(parts(uri)?.0)
}

/// The field and the keys in a resource URI.
fn parts(uri: &str) -> Option<(&str, &str)> {
    uri.strip_prefix(SCHEME)?.split_once('/')
}

impl Engine {
    /// Single-row queries (with keys in their path), offered as resources.
    fn resource_routes(&self) -> impl Iterator<Item = &Route> {
        self.api.routes.iter().filter(|r| {
            r.kind == OperationType::Query
                && !r.path_args.is_empty()
                && !self.api.hidden_from_ai.types.contains(MetaTypeName::concrete_typename(&r.ty))
        })
    }

    pub(super) fn resource_templates(&self) -> Vec<ResourceTemplate> {
        self.resource_routes()
            .map(|r| {
                let keys: Vec<String> = r.path_args.iter().map(|a| format!("{{{a}}}")).collect();
                let description = r
                    .description
                    .clone()
                    .unwrap_or_else(|| format!("One `{}` as JSON.", MetaTypeName::concrete_typename(&r.ty)));

                ResourceTemplate::new(format!("{SCHEME}{}/{}", r.field, keys.join("/")), &r.field)
                    .with_description(description)
                    .with_mime_type("application/json")
            })
            .collect()
    }

    /// The route and arguments a resource URI names.
    fn resource(&self, uri: &str) -> Option<(&Route, Map<String, Json>)> {
        let (field, keys) = parts(uri)?;
        let route = self.resource_routes().find(|r| r.field == field)?;
        let values: Vec<String> = keys.split('/').map(decode).collect();
        if values.len() != route.path_args.len() {
            return None;
        }

        let args = route.path_args.iter().cloned().zip(values.into_iter().map(Json::String)).collect();
        Some((route, args))
    }

    pub(super) async fn read_resource(
        &self,
        config: &McpConfig,
        params: ReadResourceRequestParams,
        context: Refresh,
    ) -> Result<ReadResourceResult, Fail> {
        let uri = params.uri.as_str();
        let not_found = || Fail::new(200, ErrorCode::INVALID_PARAMS, format!("Resource not found: {uri}"));
        let (route, args) = self.resource(uri).ok_or_else(not_found)?;
        let ctx = self.mcp_context(&context).await?;
        let (value, errors) =
            self.read_route(route, self.ai_view(config), args, self.session_via(ctx, Transport::Mcp)).await;
        if value.is_null() {
            let failed = errors.iter().find(|e| !is_not_found(e));
            return Err(match failed {
                Some(e) => Fail::new(200, ErrorCode::INTERNAL_ERROR, e.message.clone()),
                None => not_found(),
            });
        }

        let contents = ResourceContents::text(value.to_string(), uri).with_mime_type("application/json");
        Ok(ReadResourceResult::new(vec![contents]).with_ttl_ms(0).with_cache_scope(CacheScope::Private))
    }

    /// `subscriptions/listen`: acknowledges the resources it can follow,
    /// then streams `notifications/resources/updated` for each change, as
    /// server-sent events, until the client goes away or the query subscriptions
    /// end (e.g. at the subscription lifetime).
    pub(super) async fn listen(
        &self,
        config: &McpConfig,
        id: &RequestId,
        call: &Call<'_>,
        context: Refresh,
    ) -> Result<HttpResponse, Fail> {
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
        let ctx = self.mcp_context(&context).await?;
        let mut tag = NotificationMetaObject::new();
        tag.set_subscription_id(id.clone());

        let mut accepted = SubscriptionFilter::new();
        accepted.resource_subscriptions = Some(followed.clone());

        let ack = SubscriptionsAcknowledgedNotificationParams::new(accepted).with_meta(tag.clone());
        let ack = ServerJsonRpcMessage::notification(SubscriptionsAcknowledgedNotification::new(ack).into());
        let updates = join_all(followed.into_iter().map(|uri| {
            let mut updated = ResourceUpdatedNotificationParam::new(uri);
            updated.meta = Some(tag.clone());
            self.resource_updates(config, updated, &ctx, &context)
        }));

        let closed = ServerJsonRpcMessage::response(SubscriptionsListenResult::complete(id.clone()).into(), id.clone());
        // acknowledged once all are followed, so that no later change is missed
        let messages = updates
            .map(|updates| stream::once(async move { ack }).chain(stream::select_all(updates)))
            .flatten_stream()
            .chain(stream::once(async move { closed }));

        Ok(HttpResponse::event_stream(messages.map(|message| format!("data: {}\n\n", to_json(&message)).into_bytes())))
    }

    /// The notification `updated` for each change of the resource it names,
    /// from when the future is ready on.
    fn resource_updates(
        &self,
        config: &McpConfig,
        updated: ResourceUpdatedNotificationParam,
        ctx: &Ctx,
        context: &Refresh,
    ) -> BoxFuture<'static, BoxStream<'static, ServerJsonRpcMessage>> {
        let Some((route, args)) = self.resource(&updated.uri) else {
            return std::future::ready(stream::empty().boxed()).boxed();
        };

        let request = route.request(OperationType::Subscription, self.ai_view(config), args);

        let session = self.session_refreshing(ctx.clone(), Transport::Mcp, context.clone());
        let mut results = self.execute_stream(session, request).fuse();
        let notification = move |response: Response| {
            let notification = ResourceUpdatedNotification::new(updated.clone());
            is_update(&response).then(|| ServerJsonRpcMessage::notification(notification.into()))
        };

        async move {
            // the row as it is now: only later results are updates
            results.next().await;
            results.filter_map(move |response| std::future::ready(notification(response))).boxed()
        }
        .boxed()
    }
}

/// Whether a result says something about the row: it changed or is gone. Other
/// failures, such as a caller who lost their rights, only end the subscription.
fn is_update(response: &Response) -> bool {
    response.data != async_graphql::Value::Null || response.errors.iter().any(is_not_found)
}

fn is_not_found(error: &ServerError) -> bool {
    code_of(error.extensions.as_ref()) == Some(crate::engine::ErrorCode::NotFound.name())
}
