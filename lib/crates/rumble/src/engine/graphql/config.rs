//! What the host configures: types, queries, custom fields, limits.

use std::sync::Arc;
use std::time::Duration;

use toasty_core::schema::app::ModelId;

use crate::engine::abilities::{BoxFuture, Caller};
use crate::engine::meta::{Meta, ModelMeta, RelationMeta};
use crate::engine::session::Session;
use crate::engine::types::TypedName;
use crate::engine::{Error, ErrorReport, Resolved, Selection};

/// What a custom field returns.
#[derive(Debug, Clone)]
pub enum Output {
    /// A GraphQL type by name, e.g. `String!` or `[Int!]!`. Resolvers return
    /// its value.
    Type(String),

    /// Rows of a model. Resolvers return the rows (or their primary keys);
    /// rumble reads them again through the caller's read abilities, so
    /// nested selections and column masks work as for generated fields.
    Model { model: ModelId, list: bool, nullable: bool },
}

pub struct ResolveParams {
    pub session: Arc<Session>,

    /// The parent row as loaded, with its column mask, for fields on object
    /// types.
    pub row: Option<Arc<crate::engine::loader::Row>>,

    pub args: serde_json::Value,

    /// What the client selected of its result.
    pub selection: Selection,
}

impl ResolveParams {
    /// The parent row as JSON.
    pub fn parent(&self) -> Result<Option<serde_json::Value>, Error> {
        self.row.as_ref().map(|row| row.to_json(self.session.meta())).transpose()
    }
}

pub type Resolver = Arc<dyn Fn(ResolveParams) -> BoxFuture<Result<Resolved, Error>> + Send + Sync>;

/// Streams the values of a custom subscription field.
pub type Subscriber =
    Arc<dyn Fn(ResolveParams) -> futures_util::stream::BoxStream<'static, Result<Resolved, Error>> + Send + Sync>;

/// A custom subscription field: its own stream of events, each read as
/// [`Output`] like a custom field's result (rows through the caller's
/// abilities, which are resolved again for every event).
#[derive(Clone)]
pub struct SubscriptionDef {
    pub name: String,
    pub output: Output,
    pub args: Vec<TypedName>,
    pub description: Option<String>,
    pub subscribe: Subscriber,
}

#[derive(Clone)]
pub struct CustomField {
    pub name: String,
    pub output: Output,

    pub args: Vec<TypedName>,
    pub description: Option<String>,
    pub resolve: Resolver,

    /// Offers a mutation to AI agents as an MCP tool, without turning on
    /// every mutation (`mcp.mutations`).
    pub mcp: bool,
}

/// Decides whether a caller may use a query at all.
pub type Guard = Arc<dyn Fn(Caller) -> BoxFuture<Result<bool, Error>> + Send + Sync>;

#[derive(Clone)]
pub struct ObjectConfig {
    pub model: ModelId,
    pub type_name: String,

    /// Fields besides those of the columns and relations, or in place of them.
    pub fields: Vec<CustomField>,

    /// The columns the `search` argument looks at.
    pub search: SearchColumns,
}

impl ObjectConfig {
    pub fn new(model: ModelId, type_name: impl Into<String>) -> Self {
        Self { model, type_name: type_name.into(), fields: vec![], search: SearchColumns::default() }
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
#[derive(Clone, Debug, Default)]
#[cfg_attr(
    feature = "typescript",
    derive(serde::Deserialize, serde::Serialize, tsify::Tsify),
    serde(rename_all = "camelCase", default)
)]
pub struct Search {
    /// The similarity (0 to 1) a row needs to match; Postgres defaults to 0.3.
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub threshold: Option<f64>,
}

impl Search {
    /// Rows match from this similarity (0 to 1) on.
    pub fn threshold(threshold: f64) -> Self {
        Self { threshold: Some(threshold) }
    }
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
}

/// The relations the API shows: those between tables with an object.
pub(crate) fn exposed_relations<'a>(
    meta: &'a Meta,
    objects: &'a [ObjectConfig],
) -> impl Iterator<Item = (&'a ModelMeta, &'a RelationMeta)> {
    let is_object = |model: ModelId| objects.iter().any(|object| object.model == model);
    let models = objects.iter().map(|object| meta.model(object.model));
    let relations = models.flat_map(|model| model.relations.iter().map(move |relation| (model, relation)));
    relations.filter(move |(_, relation)| is_object(relation.target))
}

#[derive(Clone)]
pub struct CountConfig {
    pub model: ModelId,
    pub name: Option<String>,

    /// Who may count at all. Needed where an application filter applies:
    /// counts include the rows it drops.
    pub is_allowed: Option<Guard>,

    /// The action whose abilities say what counts; the read action without.
    pub list_action: Option<String>,
}

impl CountConfig {
    pub fn new(model: ModelId) -> Self {
        Self { model, name: None, is_allowed: None, list_action: None }
    }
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
    pub types: crate::engine::types::Types,

    pub limits: Limits,

    /// Shows how the API is built: answers introspection, suggests names in
    /// errors, and serves GraphiQL and the OpenAPI document.
    pub api_docs: bool,

    /// Whether the schema has fields that its caller must not learn of. Then errors
    /// suggest no names, whatever `api_docs` says.
    pub has_secrets: bool,

    /// `None` turns search off.
    pub search: Option<Search>,
}

/// How internal errors reach clients.
#[derive(Clone)]
pub struct ErrorConfig {
    /// Replaces the message of internal errors with "Unexpected error."; on
    /// unless turned off.
    pub mask: bool,

    /// Sees every internal error, e.g. to log it.
    pub report: Option<ErrorReport>,
}

impl Default for ErrorConfig {
    fn default() -> Self {
        Self { mask: true, report: None }
    }
}

/// Protects the API from expensive or abusive requests; `None` (`null` in
/// TypeScript) lifts a limit. The defaults suit production, like graphql-armor's: depth 6
/// (counting every field), complexity 5000, 50 directives, 15 aliases,
/// 16 KiB per document. Introspection counts for neither depth nor complexity.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "typescript",
    derive(serde::Deserialize, serde::Serialize, tsify::Tsify),
    serde(rename_all = "camelCase", default)
)]
pub struct Limits {
    /// Deepest allowed selection, counting every field (leaves included).
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_depth: Option<usize>,

    /// Highest allowed complexity (one point per field).
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_complexity: Option<usize>,

    /// Most directives allowed on one field.
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_directives: Option<usize>,

    /// Most aliases in one document, counted wherever a fragment with them is
    /// used, so a request can't ask for the same
    /// expensive field many times over.
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_aliases: Option<usize>,

    /// Most rows a document can return: the `limit` of each of its lists, or
    /// the default limit where it names none, multiplied with those of the
    /// lists around it, and all of them added up. Without it three lists
    /// inside of each other return a hundred times a hundred times a hundred
    /// rows. What a rule says about a list's length does not count. Default
    /// 100,000.
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_rows: Option<u64>,

    /// Largest answer in bytes, for a subscription each of its results: both the
    /// rows read for it and what is sent, about as long as its JSON. A larger
    /// one is an error with the code `RESPONSE_TOO_LARGE`. An answer takes several times its
    /// size in memory while it is made. What your own code reads doesn't
    /// count. Default 32 MiB.
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_response_bytes: Option<u64>,

    /// Longest document in bytes, checked before it is parsed. Variables don't
    /// count, so long texts belong there. Default 16 KiB.
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_document_bytes: Option<usize>,

    /// Largest request body (and WebSocket message) in bytes; larger ones
    /// get 413. Default 1 MiB.
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_body_bytes: Option<usize>,

    /// Queries running longer end with the error code `TIMEOUT` (HTTP 504
    /// over REST). Mutations and subscriptions are not cut, but each of their
    /// reads outside a transaction is. Postgres ends the read as well.
    /// Default 30 s.
    #[cfg_attr(
        feature = "typescript",
        serde(rename = "queryTimeoutMs", with = "crate::engine::millis::optional"),
        tsify(optional, type = "number | null")
    )]
    pub query_timeout: Option<Duration>,

    /// How long a guarded write or a `transaction` waits for others: for one of
    /// the transactions that may be open at once, which is one less than the
    /// connections of the pool, and for each row another transaction has
    /// locked. After that it fails with the code `TIMEOUT` and nothing of it is
    /// written. Writes that run are not cut. Default 10 s.
    #[cfg_attr(
        feature = "typescript",
        serde(rename = "writeWaitMs", with = "crate::engine::millis::optional"),
        tsify(optional, type = "number | null")
    )]
    pub write_wait: Option<Duration>,

    /// How many tables of filters and rules Postgres may join in one query. It
    /// tries the joins in many orders to find the fastest, which takes about
    /// 10 ms for ten tables, twice as long with every two or three more, and
    /// minutes for a hundred. Filters on relations beyond that find the same
    /// rows, but one by one: slower where only few rows match. Default 10.
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_filter_joins: Option<usize>,

    /// Postgres compiles statements that it takes for expensive to machine
    /// code (JIT), and an `OR` over relations always looks expensive. Compiling
    /// can take seconds, and nothing can stop it. So a statement with more
    /// subqueries of this kind runs without JIT, which costs three more round
    /// trips. One counts 2, one within it 4, then 8, and so on, as each adds
    /// about 10 ms. Default 32. With 0 every `OR` over a relation runs without
    /// JIT, with `null` none.
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_jit_subqueries: Option<u64>,

    /// WebSocket clients must send `connection_init` within this time, or
    /// the socket closes with 4408. Default 3 s.
    #[cfg_attr(
        feature = "typescript",
        serde(rename = "connectionInitTimeoutMs", with = "crate::engine::millis::optional"),
        tsify(optional, type = "number | null")
    )]
    pub connection_init_timeout: Option<Duration>,

    /// How many operations, subscriptions above all, one WebSocket connection
    /// may run at once. One more fails with an error and the others go on.
    /// Default 100.
    #[cfg_attr(feature = "typescript", tsify(optional, type = "number | null"))]
    pub max_connection_operations: Option<usize>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: Some(6),
            max_complexity: Some(5000),
            max_directives: Some(50),
            max_aliases: Some(15),
            max_rows: Some(100_000),
            max_response_bytes: Some(32 * 1024 * 1024),
            max_document_bytes: Some(16 * 1024),
            max_body_bytes: Some(1024 * 1024),
            query_timeout: Some(Duration::from_secs(30)),
            write_wait: Some(Duration::from_secs(10)),
            max_filter_joins: Some(10),
            max_jit_subqueries: Some(32),
            connection_init_timeout: Some(Duration::from_secs(3)),
            max_connection_operations: Some(100),
        }
    }
}

impl Limits {
    /// No limits on what a document may ask for and get, for development; those on
    /// requests and the database stay.
    pub fn development() -> Self {
        Self {
            max_depth: None,
            max_complexity: None,
            max_directives: None,
            max_aliases: None,
            max_rows: None,
            max_response_bytes: None,
            max_document_bytes: None,
            ..Self::default()
        }
    }
}
