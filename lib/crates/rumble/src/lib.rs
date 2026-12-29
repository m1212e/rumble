//! rumble: a GraphQL API with row and column level abilities, generated from
//! your [Toasty](https://docs.rs/toasty) models.
//!
//! You say who may do what on which rows. rumble builds the schema from your
//! models and runs every query through those rules, over HTTP, WebSockets,
//! REST and MCP.
//!
//! ```no_run
//! use rumble::RequestHead;
//! use toasty_driver_postgresql::PostgreSQL;
//!
//! #[derive(Debug, toasty::Model)]
//! struct Post {
//!     #[key]
//!     #[auto]
//!     id: i32,
//!     title: String,
//!     #[index]
//!     author_id: i32,
//! }
//!
//! /// What your rules and resolvers know about the caller.
//! struct Me {
//!     user_id: i32,
//! }
//!
//! # fn user_from(_: &RequestHead) -> Result<i32, rumble::Error> { Ok(1) }
//! # async fn setup() -> Result<(), Box<dyn std::error::Error>> {
//! let r = rumble::rumble()
//!     .models(toasty::models!(Post))
//!     .driver(PostgreSQL::new("postgresql://localhost/blog")?)
//!     // check a session or token here; an `Err` refuses the request
//!     .context(|req: RequestHead| async move { Ok(Me { user_id: user_from(&req)? }) })
//!     .connect()
//!     .await?;
//!
//! r.abilities::<Post>().allow("read");
//! r.abilities::<Post>().allow("update").when(|me: &Me| Post::fields().author_id().eq(me.user_id));
//! r.implement_object::<Post>();
//! r.implement_query::<Post>();
//!
//! # #[cfg(feature = "axum")]
//! let app: axum::Router = rumble::axum::router(r);
//! # Ok(())
//! # }
//! ```
//!
//! The repository has a [complete example](https://github.com/m1212e/rumble/tree/main/example/rust).
//!
//! # Where to find what
//!
//! - [`rumble()`] sets up an instance, [`Rumble`] configures and runs it.
//! - [`Rumble::abilities`] holds the rules, [`Rumble::implement_object`],
//!   [`Rumble::implement_query`] and [`Rumble::implement_count`] expose models.
//! - [`Rumble::query_field`], [`Rumble::mutation_field`] and
//!   [`Rumble::subscription_field`] add your own fields. Their resolvers get a
//!   [`Resolve`], whose [`Guarded`] reads and writes through the caller's
//!   abilities.
//! - `axum::router` and `tower::service` serve it.
//!
//! # Features
//!
//! - `ui` (default): GraphiQL and the API reference compiled in (about 2 MB)
//! - `axum`: a router with WebSockets
//! - `tower`: a `tower::Service` over plain `http` types
//! - `postgres`, `redis`: share changes between instances

#![cfg_attr(not(test), warn(clippy::too_many_lines))]

mod abilities;
mod action;
#[cfg(feature = "axum")]
pub mod axum;
mod column_scalars;
mod columns;
mod context;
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
pub mod scalars;
mod setup;
mod signature;
mod statement;
#[cfg(feature = "tower")]
pub mod tower;
mod ui;

pub use rumble_core::{async_graphql, change_feed, telemetry, types};
pub use rumble_derive::{Args, Enum, Input, Output, Scalar};
pub use serde_json::{Map as JsonMap, Value as Json};
pub use toasty_core::stmt::{Expr, Value};

pub use rumble_core::{
    BoxFuture, Cors, Ctx, Error, ErrorCode, ErrorReport, Grant, Limits, ListLimit, McpCall, McpCallHook, McpConfig,
    McpOAuth, Meta, Outcome, PubSubBackend, RestConfig, SUBSCRIPTION_EXPIRED, Search, Session, SharedReads,
    TelemetryConfig, Termination, WebhookConfig,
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
pub use scalars::{EmailAddress, PersonName, PhoneNumber};
pub use setup::{Setup, Toggle, rumble};
pub use signature::{Args, Id, InputType, OutputType, Raw};

/// What the derives call.
#[doc(hidden)]
pub mod __private {
    pub use crate::column_scalars::{ColumnScalar, NotEmbedded, Probe};
    pub use crate::json_schema::json_schema;
    pub use crate::signature::{from_json, to_json};
    pub use toasty::schema::inventory;
}
