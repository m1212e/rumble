//! The engine, which the Rust API ([`crate::Rumble`]) and the TypeScript package
//! (`rumble-wasm`) share.
//!
//! It knows neither Rust model types nor JavaScript: a host fills a
//! [`Builder`] with rules, objects and resolvers, and gets an [`Engine`] that
//! serves GraphQL, REST, MCP, WebSockets and webhooks from plain requests.
//!
//! **Applications use what the crate root exports.** This module is public because
//! `rumble-wasm` is a crate of its own; it changes in any release.

pub mod abilities;
mod announce;
mod answer_size;
mod batch;
mod builder;
mod callers;
pub mod catalog;
pub mod change_feed;
mod document;
mod error;
mod errors_ext;
pub mod filter;
mod foreign_keys;
pub mod graphql;
mod heavy;
pub mod http;
mod id;
mod indexes;
mod instance;
mod junctions;
pub mod loader;
pub mod mcp;
pub mod meta;
#[cfg(feature = "typescript")]
mod millis;
mod multiplex;
pub(crate) mod overdue;
mod plan;
pub mod pubsub;
mod resolved;
pub mod rest;
mod retry;
mod runtime;
pub mod scalars;
mod selection;
mod session;
mod shared;
pub mod sql_bridge;
mod subscriptions;
pub mod telemetry;
pub(crate) mod text_rows;
mod time_text;
mod tx;
pub mod types;
pub mod ui;
pub mod value;
mod warnings;
pub mod webhook;
pub mod where_input;
pub mod ws;

pub use async_graphql;
pub use serde_json::Value as Json;

pub use self::http::{Body, Cors, HttpConfig, HttpRequest, HttpResponse};
pub use abilities::{
    AppFilter, BoxFuture, Caller, Ctx, FilterRows, Grant, JointGrants, JointRule, ListLimit, Outcome, Registry, Rule,
    RuleId,
};
pub use answer_size::RESPONSE_TOO_LARGE;
pub use batch::SharedReads;
pub use builder::{AiDetect, Builder, DEFAULT_LIMIT, Warn};
pub use callers::{Callers, marked_caller};
pub(crate) use document::Operation;
pub use error::{DatabaseError, Error, ErrorCode, ErrorReport, ReadDatabaseError};
pub use graphql::{
    CountConfig, CustomField, ErrorConfig, Limits, ObjectConfig, Output, QueryConfig, ResolveParams, Resolver,
    SchemaConfig, Search, SearchColumns, Subscriber, SubscriptionDef,
};
pub use id::random_id;
pub use instance::Engine;
#[cfg(feature = "runtime-schema")]
pub(crate) use instance::Known;
pub use mcp::{McpCall, McpCallHook, McpConfig, McpOAuth};
pub use meta::Meta;
pub use overdue::RunApart;
pub use pubsub::PubSubBackend;
pub use resolved::Resolved;
pub use rest::RestConfig;
pub use runtime::{Runtime, Sleep, Spawn};
pub use selection::Selection;
pub use session::{Session, Transport};
#[cfg(feature = "runtime-schema")]
pub(crate) use subscriptions::Ending;
pub use subscriptions::{SCHEMA_CHANGED, SUBSCRIPTION_EXPIRED};
pub use telemetry::TelemetryConfig;
pub use tx::{Slot, Transaction};
pub use webhook::WebhookConfig;
pub use ws::WsOutput;
