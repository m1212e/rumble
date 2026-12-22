//! What the host configures: types, queries, custom fields, limits.

use std::sync::Arc;

use toasty_core::schema::app::ModelId;

use crate::Error;
use crate::abilities::{BoxFuture, Ctx};
use crate::session::Session;

/// What a custom field returns.
#[derive(Debug, Clone)]
pub enum Output {
    /// A GraphQL type by name, e.g. `String!` or `[Int!]!`. Resolvers return
    /// its value as JSON.
    Type(String),
    /// Rows of a model. Resolvers return the rows (or their primary keys);
    /// rumble reads them again through the caller's read abilities, so
    /// nested selections and column masks work as for generated fields.
    Model { model: ModelId, list: bool, nullable: bool },
}

pub struct ResolveParams {
    pub session: Arc<Session>,
    /// The parent row as JSON, for fields on object types.
    pub parent: Option<serde_json::Value>,
    /// The parent row as loaded, with its column mask.
    pub row: Option<Arc<crate::loader::Row>>,
    pub args: serde_json::Value,
}

pub type Resolver = Arc<dyn Fn(ResolveParams) -> BoxFuture<Result<serde_json::Value, Error>> + Send + Sync>;

/// Streams the values of a custom subscription field.
pub type Subscriber = Arc<
    dyn Fn(ResolveParams) -> futures_util::stream::BoxStream<'static, Result<serde_json::Value, Error>> + Send + Sync,
>;

/// A custom subscription field: its own stream of events, each read as
/// [`Output`] like a custom field's result (rows through the caller's
/// abilities, which are resolved again for every event).
#[derive(Clone)]
pub struct SubscriptionDef {
    pub name: String,
    pub output: Output,
    pub args: Vec<(String, String)>,
    /// Argument name and description.
    pub arg_descriptions: Vec<(String, String)>,
    pub description: Option<String>,
    pub subscribe: Subscriber,
}

#[derive(Clone)]
pub struct CustomField {
    pub name: String,
    pub output: Output,
    /// Argument name and GraphQL type, e.g. `("id", "ID!")`.
    pub args: Vec<(String, String)>,
    /// Argument name and description.
    pub arg_descriptions: Vec<(String, String)>,
    pub description: Option<String>,
    pub resolve: Resolver,
    /// A mutation offered to AI agents as an MCP tool (see [`McpTool`]).
    pub mcp: Option<McpTool>,
}

/// A mutation field offered as an MCP tool, without turning on every
/// mutation (`mcp.mutations`).
#[derive(Clone, Copy, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpTool {
    /// The first call answers with a preview of what would run; the agent
    /// has to call again with `confirm: true`. For changes that reach
    /// people (messages, invitations) or can't be undone.
    pub confirm: bool,
}

pub type Guard = Arc<dyn Fn(Ctx) -> BoxFuture<Result<bool, Error>> + Send + Sync>;

#[derive(Clone)]
pub struct ObjectConfig {
    pub model: ModelId,
    pub type_name: String,
    pub fields: Vec<CustomField>,
    /// The columns the `search` argument looks at.
    pub search: SearchColumns,
}

impl ObjectConfig {
    pub fn new(model: ModelId, type_name: impl Into<String>) -> Self {
        Self { model, type_name: type_name.into(), fields: vec![], search: SearchColumns::default() }
    }

    /// Names the GraphQL type.
    pub fn name(&mut self, type_name: impl Into<String>) -> &mut Self {
        self.type_name = type_name.into();
        self
    }

    /// Searches only these columns (default: every text column).
    pub fn search<S: Into<String>>(&mut self, columns: impl IntoIterator<Item = S>) -> &mut Self {
        self.search = SearchColumns::Only(columns.into_iter().map(Into::into).collect());
        self
    }

    /// No `search` argument for this type.
    pub fn no_search(&mut self) -> &mut Self {
        self.search = SearchColumns::Off;
        self
    }
}

/// Which columns of a model fuzzy search looks at.
#[derive(Clone, Debug, Default)]
pub enum SearchColumns {
    /// Every text column.
    #[default]
    Text,
    /// No search argument for this model.
    Off,
    /// Only these columns.
    Only(Vec<String>),
}

/// Fuzzy search with pg_trgm on list queries and relations.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
#[serde(rename_all = "camelCase", default)]
pub struct Search {
    /// The similarity (0 to 1) a row needs to match; Postgres defaults to 0.3.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub threshold: Option<f64>,
}

#[derive(Clone)]
pub struct QueryConfig {
    pub model: ModelId,
    pub list_name: Option<String>,
    pub single_name: Option<String>,
    /// The action the list query checks; `read` by default.
    pub list_action: Option<String>,
    /// The action the single query checks; `read` by default.
    pub read_action: Option<String>,
}

impl QueryConfig {
    pub fn new(model: ModelId) -> Self {
        Self { model, list_name: None, single_name: None, list_action: None, read_action: None }
    }

    /// Renames the list query (default: the plural, `posts`).
    pub fn list_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.list_name = Some(name.into());
        self
    }

    /// Renames the single query (default: the singular, `post`).
    pub fn single_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.single_name = Some(name.into());
        self
    }

    /// The action the list query checks (default `read`).
    pub fn list_action(&mut self, action: impl crate::Action) -> &mut Self {
        self.list_action = Some(action.name().to_owned());
        self
    }

    /// The action the single query checks (default `read`).
    pub fn read_action(&mut self, action: impl crate::Action) -> &mut Self {
        self.read_action = Some(action.name().to_owned());
        self
    }
}

impl CountConfig {
    /// Renames the query (default: `postsCount`).
    pub fn name(&mut self, name: impl Into<String>) -> &mut Self {
        self.name = Some(name.into());
        self
    }

    /// The action whose rules decide what is counted (default `read`).
    pub fn list_action(&mut self, action: impl crate::Action) -> &mut Self {
        self.list_action = Some(action.name().to_owned());
        self
    }

    /// Lets only callers `allowed` approves count at all.
    pub fn is_allowed<C: Send + Sync + 'static>(
        &mut self,
        allowed: impl Fn(&C) -> bool + Send + Sync + 'static,
    ) -> &mut Self {
        let allowed = Arc::new(allowed);
        self.is_allowed = Some(Arc::new(move |ctx: Ctx| {
            let allowed = allowed.clone();
            Box::pin(async move { Ok(crate::typed::context::<C>(&ctx).map(|c| allowed(c)).unwrap_or(false)) })
        }));
        self
    }
}

#[derive(Clone)]
pub struct CountConfig {
    pub model: ModelId,
    pub name: Option<String>,
    pub is_allowed: Option<Guard>,
    pub list_action: Option<String>,
}

#[derive(Clone, Default)]
pub struct SchemaConfig {
    pub objects: Vec<ObjectConfig>,
    pub queries: Vec<QueryConfig>,
    pub counts: Vec<CountConfig>,
    pub query_fields: Vec<CustomField>,
    pub mutation_fields: Vec<CustomField>,
    pub subscription_fields: Vec<SubscriptionDef>,
    pub errors: ErrorConfig,
    /// Scalars, input and object types for custom fields.
    pub types: crate::types::Types,
    pub limits: Limits,
    /// `None` turns search off.
    pub search: Option<Search>,
}

/// How internal errors reach clients.
#[derive(Clone, Default)]
pub struct ErrorConfig {
    /// Replaces the message of internal errors with "Unexpected error.".
    pub mask: bool,
    /// Sees every internal error, e.g. to log it.
    pub report: Option<Arc<dyn Fn(&Error) + Send + Sync>>,
}

/// Protects the API from expensive or abusive requests; `null` lifts a
/// limit. The defaults suit production, as graphql-armor's: depth 6
/// (counting every field), complexity 5000, 50 directives, 15 aliases,
/// 1000 tokens, no introspection and no "did you mean" hints. API docs mode
/// lifts these; the request limits (body size, timeout, WebSocket
/// initialisation) always apply.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
#[serde(rename_all = "camelCase", default)]
pub struct Limits {
    /// Deepest allowed selection, counting every field (leaves included).
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_depth: Option<usize>,
    /// Highest allowed complexity (one point per field).
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_complexity: Option<usize>,
    /// Most directives allowed on one field.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_directives: Option<usize>,
    /// Most aliases in one document, so a request can't ask for the same
    /// expensive field many times over.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_aliases: Option<usize>,
    /// Most tokens in one document, checked before it is parsed.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_tokens: Option<usize>,
    /// Largest request body (and WebSocket message) in bytes; larger ones
    /// get 413. Default 1 MiB.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub max_body_bytes: Option<usize>,
    /// Queries running longer end with the error code `TIMEOUT` (HTTP 504
    /// over REST). Mutations and subscriptions are not cut. Default 30 s.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub query_timeout_ms: Option<u64>,
    /// WebSocket clients must send `connection_init` within this time, or
    /// the socket closes with 4408. Default 3 s.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub connection_init_timeout_ms: Option<u64>,
    /// Answers introspection queries (the schema, for tools and explorers)
    /// and suggests field names in errors.
    #[serde(skip)]
    pub introspection: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: Some(6),
            max_complexity: Some(5000),
            max_directives: Some(50),
            max_aliases: Some(15),
            max_tokens: Some(1000),
            max_body_bytes: Some(1024 * 1024),
            query_timeout_ms: Some(30_000),
            connection_init_timeout_ms: Some(3_000),
            introspection: false,
        }
    }
}

impl Limits {
    /// No limits on what a document may ask for, introspection on; the
    /// request limits stay.
    pub fn development() -> Self {
        Self::default().lift_document_limits()
    }

    /// Lifts the limits on documents and turns introspection on.
    pub fn lift_document_limits(self) -> Self {
        Self {
            max_depth: None,
            max_complexity: None,
            max_directives: None,
            max_aliases: None,
            max_tokens: None,
            introspection: true,
            ..self
        }
    }
}
