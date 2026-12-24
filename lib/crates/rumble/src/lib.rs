//! rumble: a GraphQL API with row and column level abilities, generated from
//! your Toasty models.
//!
//! One engine serves the Rust crate and, compiled to wasm, the TypeScript
//! package. Hosts supply the database driver, the request context and their
//! own resolvers; rumble builds the schema, resolves abilities and runs every
//! query through Toasty.

/// The engine's own modules and types: public with the `internal` feature
/// (for the wasm crate and the engine's tests), crate-private otherwise.
macro_rules! internal {
    (mod $name:ident;) => {
        #[cfg(feature = "internal")]
        pub mod $name;
        // what only the wasm crate uses is unused without it
        #[cfg(not(feature = "internal"))]
        #[allow(dead_code)]
        mod $name;
    };
    (use $($path:tt)*) => {
        #[cfg(feature = "internal")]
        pub use $($path)*
        #[cfg(not(feature = "internal"))]
        #[allow(unused_imports)]
        pub(crate) use $($path)*
    };
}

internal! { mod abilities; }

#[cfg(feature = "axum")]
pub mod axum;

mod batch;

#[cfg_attr(not(feature = "internal"), allow(dead_code))]
mod engine;

internal! { mod catalog; }
pub mod change_feed;
mod error;
mod errors_ext;
pub mod fields;
internal! { mod filter; }
internal! { mod graphql; }
mod guard;
internal! { mod http; }
mod id;
mod instance;
internal! { mod loader; }
internal! { mod mcp; }
internal! { mod meta; }
mod multiplex;
internal! { mod options; }
mod plan;
pub mod pubsub;
internal! { mod rest; }
pub mod scalars;
mod session;
pub mod setup;
internal! { mod sql_bridge; }
pub mod telemetry;

#[cfg(feature = "tower")]
pub mod tower;

mod tx;
pub mod typed;
pub mod types;
internal! { mod ui; }
internal! { mod value; }
internal! { mod webhook; }
internal! { mod where_input; }
internal! { mod ws; }

pub use abilities::{BoxFuture, Ctx, Grant, Outcome};

internal! { use abilities::{AppFilter, FilterRows, Registry, Rule, RuleId}; }
pub use async_graphql;

internal! { use catalog::Catalog; }
pub use error::{Error, ErrorCode};
pub use fields::{Args, Id, InputType, OutputType, Raw};
pub use graphql::{Limits, Search};

internal! { use graphql::{
    CountConfig, CustomField, ErrorConfig, ObjectConfig, Output, QueryConfig, ResolveParams, Resolver,
    SchemaConfig, SearchColumns, Subscriber, SubscriptionDef,
}; }

pub use self::http::Cors;

internal! { use self::http::{Body, HttpConfig, HttpRequest, HttpResponse}; }
pub use instance::{RequestHead, Rumble};
pub use mcp::{McpCall, McpCallHook, McpConfig, McpOAuth};

internal! { use id::random_id; }
internal! { use meta::Meta; }
internal! { use options::{Options, Toggle}; }
pub use pubsub::PubSubBackend;
pub use rest::RestConfig;
pub use rumble_derive::{Args, Enum, Input, Output};
pub use serde_json::{Map as JsonMap, Value as Json};
pub use session::Session;
pub use setup::{ErrorReport, Setup, rumble};
pub use telemetry::TelemetryConfig;
pub use toasty_core::stmt::{Expr, Value};

internal! { use tx::Transaction; }

pub use typed::{
    Action, Actions, CountBuilder, FieldBuilder, FilterArgs, FilterBuilder, Guarded, GuardedRequest, IntoOutput,
    ModelAbilities, ObjectBuilder, QueryBuilder, Resolve, RuleBuilder, SubscriptionBuilder, Tx,
};
pub use webhook::{Termination, WebhookConfig};

internal! { use ws::WsOutput; }

internal! { use engine::{AiDetect, Builder, Engine}; }
pub use engine::SUBSCRIPTION_EXPIRED;
pub(crate) use engine::clone_response;
