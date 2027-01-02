//! The Rust API: sets the engine up from Toasty models, and turns rules and
//! resolvers written in Rust into the ones the engine takes.

mod abilities;
mod action;
#[cfg(feature = "axum")]
pub mod axum;
mod column_scalars;
mod columns;
mod context;
mod described;
mod fields;
mod guarded;
mod instance;
mod json_schema;
mod models;
mod output;
pub mod pubsub;
mod resolve;
mod rows;
mod running;
#[cfg(feature = "runtime-schema")]
mod runtime_schema;
pub mod scalars;
mod setup;
mod signature;
mod statement;
#[cfg(feature = "tower")]
pub mod tower;
mod ui;

pub use crate::engine::{async_graphql, change_feed, telemetry, types};
pub use rumble_derive::{Args, Enum, Input, Output, Scalar};
pub use serde_json::{Map as JsonMap, Value as Json};
pub use toasty_core::stmt::{Expr, Value};

pub use crate::engine::{
    BoxFuture, Cors, Ctx, Error, ErrorCode, ErrorReport, Grant, Limits, ListLimit, McpCall, McpCallHook, McpConfig,
    McpOAuth, Meta, Outcome, PubSubBackend, RestConfig, SCHEMA_CHANGED, SUBSCRIPTION_EXPIRED, Search, Selection,
    Session, SharedReads, TelemetryConfig, WebhookConfig,
};

pub use abilities::{FilterArgs, FilterBuilder, IntoRule, ModelAbilities, PrefetchedFilter, RuleBuilder};
pub use action::{Action, Actions};
pub use columns::{Columns, column};
pub use context::RequestHead;
pub use fields::{FieldBuilder, FieldKind, MutationField, ObjectField, QueryField, SubscriptionBuilder};
pub use guarded::{Guarded, GuardedRequest};
pub use instance::Rumble;
pub use models::{CountBuilder, IntoGuard, ObjectBuilder, QueryBuilder};
pub use output::IntoOutput;
pub use resolve::{Resolve, Tx};
#[cfg(feature = "runtime-schema")]
pub use runtime_schema::{
    Condition, ConditionField, Entity, EntityNames, EntityOrder, EntityQuery, RuntimeRule, RuntimeSchema,
    RuntimeTables, SchemaRefresh, Stored, TableGrant, field,
};
pub use scalars::{EmailAddress, PersonName, PhoneNumber};
pub use setup::{Setup, Toggle, rumble};
pub use signature::{Args, Id, InputType, OutputType, Raw};

/// What the derives call.
#[doc(hidden)]
pub mod __private {
    pub use super::column_scalars::{ColumnScalar, NotEmbedded, Probe};
    pub use super::json_schema::json_schema;
    pub use super::signature::{from_json, to_json};
    pub use toasty::schema::inventory;
}
