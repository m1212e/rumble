//! The routes that start and stop a webhook subscription, and its messages.

use async_graphql::parser::types::OperationType;
use serde_json::{Map, Value as Json, json};

use super::add_path;
use crate::engine::rest::Route;
use crate::engine::webhook::End;

/// The tag of the routes.
pub(super) const TAG: &str = "Webhooks";

pub(super) const DESCRIPTION: &str = "Subscriptions delivered to your URL, in the shape of Apollo's callback protocol \
     and signed as Standard Webhooks says.";

/// `content` with the schema `name`.
fn content(name: &str) -> Json {
    json!({ "application/json": { "schema": { "$ref": format!("#/components/schemas/{name}") } } })
}

pub(super) fn add_paths(base: &str, paths: &mut Map<String, Json>) {
    let create = json!({ "post": {
        "operationId": "webhook_create",
        "tags": [TAG],
        "description": "Starts a subscription; its results are POSTed to `url`.",
        "requestBody": { "required": true, "content": content("WebhookCreateBody") },
        "responses": {
            "200": { "description": "The subscription started", "content": content("WebhookCreated") },
        },
        "callbacks": { "message": { "{$request.body#/url}": { "post": message() } } },
    } });

    let stop = json!({ "delete": {
        "operationId": "webhook_delete",
        "tags": [TAG],
        "description": "Stops a subscription. One that ended already is fine, too.",
        "parameters": [{ "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }],
        "responses": {
            "200": { "description": "The subscription stops", "content": content("WebhookStopped") },
        },
    } });

    add_path(paths, format!("{base}/webhook"), create);
    add_path(paths, format!("{base}/webhook/{{id}}"), stop);
}

/// A request to the target.
fn message() -> Json {
    let header = |name: &str, required: bool, description: &str| {
        let schema = json!({ "type": "string" });
        json!({ "name": name, "in": "header", "required": required, "schema": schema, "description": description })
    };

    json!({
        "parameters": [
            header("webhook-id", true, "The same for every try of a message."),
            header("webhook-timestamp", true, "When it was sent, in seconds since 1970."),
            header("webhook-signature", true, "Made with the `secret`, see https://www.standardwebhooks.com."),
            header(
                "webhook-challenge",
                false,
                "Only with the action `check`: answer it in the header `webhook-challenge-response`.",
            ),
        ],
        "requestBody": { "required": true, "content": content("WebhookMessage") },
        "responses": {
            "2XX": { "description": "Taken" },
            "404": { "description": "Ends the subscription" },
            "410": { "description": "Ends the subscription" },
            "default": { "description": "Tried again" },
        },
    })
}

pub(super) fn add_schemas(routes: &[Route], schemas: &mut Map<String, Json>) {
    let subscriptions: Vec<&str> =
        routes.iter().filter(|r| r.kind == OperationType::Subscription).map(|r| r.field.as_str()).collect();

    let id = json!({ "type": "string", "description": "Stops the subscription." });
    let create = json!({
        "type": "object",
        "required": ["subscription", "url"],
        "properties": {
            "subscription": { "type": "string", "enum": subscriptions, "description": "The subscription field." },
            "variables": { "type": "object", "description": "The subscription's arguments." },
            "url": { "type": "string", "format": "uri", "description": "Where messages are POSTed." },
            "secret": {
                "type": "string",
                "description": "Signs the messages, instead of a new one: `whsec_` and 24 to 64 bytes in base64.",
            },
            "verifier": { "type": "string", "description": "Comes back with every message." },
        },
    });

    let created = json!({
        "type": "object",
        "required": ["id", "secret"],
        "properties": { "id": id, "secret": { "type": "string", "description": "Verifies the messages." } },
    });

    schemas.insert("WebhookCreateBody".into(), create);
    schemas.insert("WebhookCreated".into(), created);
    schemas.insert(
        "WebhookStopped".into(),
        json!({ "type": "object", "required": ["id"], "properties": { "id": { "type": "string" } } }),
    );
    schemas.insert("WebhookMessage".into(), message_schema());
}

fn message_schema() -> Json {
    let code = json!({ "type": "string", "enum": End::codes().collect::<Vec<_>>() });
    let error = json!({
        "type": "object",
        "properties": {
            "message": { "type": "string" },
            "extensions": { "type": "object", "properties": { "code": code } },
        },
    });

    json!({
        "type": "object",
        "required": ["kind", "action", "id"],
        "properties": {
            "kind": { "const": "subscription" },
            "action": {
                "enum": ["check", "next", "complete"],
                "description": "`next` brings a result, `complete` is the last message.",
            },
            "id": { "type": "string", "description": "The subscription." },
            "verifier": { "type": "string", "description": "The one given at the start." },
            "payload": { "type": "object", "description": "With `next`: the GraphQL result." },
            "errors": { "type": "array", "items": error, "description": "With `complete`: what went wrong, if anything." },
        },
    })
}
