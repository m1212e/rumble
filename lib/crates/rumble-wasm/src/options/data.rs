//! The options of `rumble()` that are plain data, as users of the TypeScript
//! package write them, and what they are to the engine. The TypeScript types
//! are generated from these structs, comments included.

use std::marker::PhantomData;
use std::time::Duration;

use rumble_core::{Builder, change_feed};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use tsify::Tsify;

/// The engine-wide options of `rumble({...})`.
#[derive(Default, Deserialize, Serialize, Tsify)]
#[serde(rename_all = "camelCase", default)]
pub struct Options {
    /// Caps list reads that ask for no limit.
    #[tsify(optional, type = "number | null")]
    pub default_limit: Option<i64>,

    /// Fuzzy search (Postgres pg_trgm): list queries and relations get a
    /// `search: { term, fields }` argument, results come closest first. The
    /// first search installs the extension if it is missing.
    ///
    /// @default true
    #[tsify(optional)]
    pub search: Option<Toggle<Search>>,

    /// Discloses the API's structure: answers introspection, serves the
    /// OpenAPI document and GraphiQL to browsers, shows internal error
    /// messages and lifts the document limits (depth, complexity, ...). The
    /// TS package defaults it to `NODE_ENV === "development"`.
    #[tsify(optional)]
    pub api_docs: Option<bool>,

    /// Request and document limits (see `apiDocs`).
    #[tsify(optional)]
    pub limits: Option<Limits>,

    /// Which other origins may call the API. Without it no CORS headers are
    /// sent, so a cookie session is never usable cross-site.
    #[tsify(optional)]
    pub cors: Option<Cors>,

    /// Compresses responses over 1 KiB with gzip for clients that accept
    /// it. Turn it off when a proxy in front compresses already. Default on.
    #[tsify(optional)]
    pub compression: Option<bool>,

    /// Serves REST routes next to GraphQL, one per root field, described at
    /// `{basePath}/openapi.json` (with `apiDocs`). `true` uses `/api`.
    ///
    /// - Queries answer `QUERY` with the arguments as a JSON body, and `GET`
    ///   with them in the query string: `QUERY /api/users`, `GET /api/user/{id}`.
    /// - Mutations answer `POST`, or the verb their name starts with:
    ///   `deleteBook(id: ID!)` is `DELETE /api/deleteBook/{id}`, likewise for
    ///   `put`, `patch` and `post`.
    /// - Related rows come as their primary key (`"author": { "id": "a1" }`),
    ///   as in SOFA, after `relationDepth` levels returned in full.
    #[tsify(optional)]
    pub rest: Option<Toggle<RestConfig>>,

    /// Serves the API as MCP tools for AI agents (Streamable HTTP), at
    /// `/mcp` with `true`. Every query is a tool, mutations with
    /// `mutations: true`. Calls run through the caller's abilities, and
    /// callers over MCP are AI callers.
    #[tsify(optional)]
    pub mcp: Option<Toggle<McpConfig>>,

    /// Ends every subscription (query subscriptions and subscription fields) after
    /// this many seconds with the error code `SUBSCRIPTION_EXPIRED`, so a
    /// client resubscribes and nothing outlives a forgotten or broken
    /// client. Off by default.
    #[tsify(optional)]
    pub max_subscription_lifetime_seconds: Option<f64>,

    /// How long a query subscription waits after a change before it runs again,
    /// collecting the changes that arrive meanwhile into one run (default
    /// 100). 0 runs at once.
    #[tsify(optional)]
    pub subscription_debounce_ms: Option<f64>,

    /// Lets query subscriptions that can't differ (same query, variables and
    /// resolved abilities, no host code reading the context) share one
    /// run per change (default true).
    #[tsify(optional)]
    pub multiplex_subscriptions: Option<bool>,

    /// Follows writes made outside rumble (other services, migrations,
    /// psql) through Postgres logical decoding, so query subscriptions see them
    /// without announcing them by hand. Needs `wal_level = logical`. Off by
    /// default.
    #[tsify(optional)]
    pub change_feed: Option<Toggle<ChangeFeed>>,
}

impl Options {
    pub fn apply(self, b: &mut Builder) {
        b.default_limit = self.default_limit;
        if let Some(search) = self.search {
            b.schema.search = search.options().map(Into::into);
        }

        b.schema.limits = self.limits.unwrap_or_default().into();

        b.http.cors = self.cors.map(Into::into);
        b.http.compression = self.compression.unwrap_or(true);
        b.http.rest = self.rest.and_then(Toggle::options).map(Into::into);
        b.http.mcp = self.mcp.and_then(Toggle::options).map(Into::into);

        b.max_subscription_lifetime = self.max_subscription_lifetime_seconds.and_then(duration);
        if let Some(ms) = self.subscription_debounce_ms {
            b.subscription_debounce = duration(ms / 1000.0);
        }

        b.multiplex_subscriptions = self.multiplex_subscriptions.unwrap_or(true);
        b.change_feed = self.change_feed.and_then(Toggle::options).map(Into::into);

        if self.api_docs == Some(true) {
            b.disclose_api();
        }
    }
}

/// A time of the options; zero and less mean none.
pub(super) fn duration(seconds: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(seconds).ok().filter(|time| !time.is_zero())
}

/// `true` for the defaults, `false` for off, or the options themselves.
#[derive(Serialize, Tsify)]
#[serde(untagged)]
pub enum Toggle<T> {
    On(bool),
    With(T),
}

impl<T: Default> Toggle<T> {
    /// The options, or `None` when off.
    pub fn options(self) -> Option<T> {
        match self {
            Toggle::On(true) => Some(T::default()),
            Toggle::On(false) => None,
            Toggle::With(t) => Some(t),
        }
    }
}

/// By hand, as deriving it for an untagged enum copies the value first, which
/// JS functions among the options don't survive.
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Toggle<T> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct ToggleVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ToggleVisitor<T> {
            type Value = Toggle<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("true, false or an object of options")
            }

            fn visit_bool<E: de::Error>(self, on: bool) -> Result<Self::Value, E> {
                Ok(Toggle::On(on))
            }

            fn visit_map<A: MapAccess<'de>>(self, options: A) -> Result<Self::Value, A::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(options)).map(Toggle::With)
            }
        }

        de.deserialize_any(ToggleVisitor(PhantomData))
    }
}

/// Fuzzy search with pg_trgm on list queries and relations.
#[derive(Default, Deserialize, Serialize, Tsify)]
#[serde(rename_all = "camelCase", default)]
pub struct Search {
    /// The similarity (0 to 1) a row needs to match; Postgres defaults to 0.3.
    #[tsify(optional)]
    pub threshold: Option<f64>,
}

impl From<Search> for rumble_core::Search {
    fn from(Search { threshold }: Search) -> Self {
        Self { threshold }
    }
}

/// Protects the API from expensive or abusive requests; `null` lifts a
/// limit. The defaults suit production, as graphql-armor's: depth 6
/// (counting every field), complexity 5000, 50 directives, 15 aliases,
/// 1000 tokens, no introspection and no "did you mean" hints. API docs mode
/// lifts these; the request limits (body size, timeout, WebSocket
/// initialisation) always apply.
#[derive(Deserialize, Serialize, Tsify)]
#[serde(rename_all = "camelCase", default)]
pub struct Limits {
    /// Deepest allowed selection, counting every field (leaves included).
    #[tsify(optional, type = "number | null")]
    pub max_depth: Option<usize>,

    /// Highest allowed complexity (one point per field).
    #[tsify(optional, type = "number | null")]
    pub max_complexity: Option<usize>,

    /// Most directives allowed on one field.
    #[tsify(optional, type = "number | null")]
    pub max_directives: Option<usize>,

    /// Most aliases in one document, so a request can't ask for the same
    /// expensive field many times over.
    #[tsify(optional, type = "number | null")]
    pub max_aliases: Option<usize>,

    /// Most tokens in one document, checked before it is parsed.
    #[tsify(optional, type = "number | null")]
    pub max_tokens: Option<usize>,

    /// Largest request body (and WebSocket message) in bytes; larger ones
    /// get 413. Default 1 MiB.
    #[tsify(optional, type = "number | null")]
    pub max_body_bytes: Option<usize>,

    /// Queries running longer end with the error code `TIMEOUT` (HTTP 504
    /// over REST). Mutations and subscriptions are not cut. Default 30 s.
    #[tsify(optional, type = "number | null")]
    pub query_timeout_ms: Option<u64>,

    /// WebSocket clients must send `connection_init` within this time, or
    /// the socket closes with 4408. Default 3 s.
    #[tsify(optional, type = "number | null")]
    pub connection_init_timeout_ms: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        let limits = rumble_core::Limits::default();
        let ms = |time: Duration| time.as_millis() as u64;

        Self {
            max_depth: limits.max_depth,
            max_complexity: limits.max_complexity,
            max_directives: limits.max_directives,
            max_aliases: limits.max_aliases,
            max_tokens: limits.max_tokens,
            max_body_bytes: limits.max_body_bytes,
            query_timeout_ms: limits.query_timeout.map(ms),
            connection_init_timeout_ms: limits.connection_init_timeout.map(ms),
        }
    }
}

impl From<Limits> for rumble_core::Limits {
    fn from(limits: Limits) -> Self {
        Self {
            max_depth: limits.max_depth,
            max_complexity: limits.max_complexity,
            max_directives: limits.max_directives,
            max_aliases: limits.max_aliases,
            max_tokens: limits.max_tokens,
            max_body_bytes: limits.max_body_bytes,
            query_timeout: limits.query_timeout_ms.map(Duration::from_millis),
            connection_init_timeout: limits.connection_init_timeout_ms.map(Duration::from_millis),
            introspection: false,
        }
    }
}

/// Which other origins may call the API.
#[derive(Default, Deserialize, Serialize, Tsify)]
#[serde(rename_all = "camelCase", default)]
pub struct Cors {
    /// Allowed origins, `*` for any (never combined with credentials). `*`
    /// covers HTTP requests only: WebSocket connections and the MCP
    /// endpoint accept listed origins (and the server's own) only, since
    /// browsers send cookies along with those whatever CORS says.
    pub origins: Vec<String>,

    /// Lets the browser send cookies and authorization headers.
    pub credentials: bool,

    /// Request headers the browser may send (default: whatever it asks for).
    #[tsify(optional)]
    pub allowed_headers: Option<Vec<String>>,

    /// Seconds a preflight answer may be cached.
    #[tsify(optional)]
    pub max_age: Option<u32>,
}

impl From<Cors> for rumble_core::Cors {
    fn from(Cors { origins, credentials, allowed_headers, max_age }: Cors) -> Self {
        Self { origins, credentials, allowed_headers, max_age }
    }
}

/// REST routes next to GraphQL, one per root field.
#[derive(Deserialize, Serialize, Tsify)]
#[serde(rename_all = "camelCase", default)]
pub struct RestConfig {
    /// Where the routes live (default `/api`).
    pub base_path: String,

    /// How many levels of relations are returned in full before related
    /// rows come as their primary key only. `0` (the default, as in SOFA):
    /// `{ "id": "b1", "author": { "id": "a1" } }`; `1`: the author in full,
    /// with its own relations as keys.
    pub relation_depth: usize,
}

impl Default for RestConfig {
    fn default() -> Self {
        let rumble_core::RestConfig { base_path, relation_depth, .. } = Default::default();
        Self { base_path, relation_depth }
    }
}

impl From<RestConfig> for rumble_core::RestConfig {
    fn from(RestConfig { base_path, relation_depth }: RestConfig) -> Self {
        Self { base_path, relation_depth, webhooks: None }
    }
}

/// The MCP endpoint.
#[derive(Deserialize, Serialize, Tsify)]
#[serde(rename_all = "camelCase", default)]
pub struct McpConfig {
    /// Where the endpoint is served (default `/mcp`).
    pub path: String,

    /// Offers mutation fields as tools too (default: queries only).
    pub mutations: bool,

    /// Levels of relations returned in full before related rows come as
    /// their keys (default 1).
    pub relation_depth: usize,

    /// The server name agents see (default `rumble`).
    pub name: String,

    /// The server version agents see.
    pub version: String,

    /// Tells agents how to use the tools.
    #[tsify(optional)]
    pub instructions: Option<String>,

    /// Browser origins that may call the endpoint, besides the listed CORS
    /// origins (`*` does not count). MCP clients that are programs send no
    /// origin and need none.
    pub allowed_origins: Vec<String>,

    /// Sign-in with OAuth 2.1: the endpoint becomes a protected resource
    /// (RFC 9728), so MCP clients find your authorization server and send
    /// its access tokens. Checking a token stays in your context function:
    /// fail it with an unauthenticated error and the client is asked to
    /// sign in again. Only requests to this endpoint count as AI callers
    /// by themselves: a context function that accepts these tokens on the
    /// GraphQL and REST endpoints too should check the token's audience,
    /// or mark its callers with `isAI`, so what is hidden from AI stays
    /// hidden there.
    #[tsify(optional)]
    pub oauth: Option<McpOAuth>,
}

impl Default for McpConfig {
    fn default() -> Self {
        let mcp = rumble_core::McpConfig::default();

        Self {
            path: mcp.path,
            mutations: mcp.mutations,
            relation_depth: mcp.relation_depth,
            name: mcp.name,
            version: mcp.version,
            instructions: None,
            allowed_origins: vec![],
            oauth: None,
        }
    }
}

impl From<McpConfig> for rumble_core::McpConfig {
    fn from(mcp: McpConfig) -> Self {
        Self {
            path: mcp.path,
            mutations: mcp.mutations,
            relation_depth: mcp.relation_depth,
            name: mcp.name,
            version: mcp.version,
            instructions: mcp.instructions,
            allowed_origins: mcp.allowed_origins,
            oauth: mcp.oauth.map(Into::into),
        }
    }
}

/// The endpoint as an OAuth protected resource.
#[derive(Default, Deserialize, Serialize, Tsify)]
#[serde(rename_all = "camelCase", default)]
pub struct McpOAuth {
    /// The endpoint's public URL, which tokens must be issued for, e.g.
    /// `https://app.example.org/mcp`.
    pub resource: String,

    /// Issuer URLs of the authorization servers that sign callers in.
    pub authorization_servers: Vec<String>,

    /// Scopes clients may ask for.
    pub scopes_supported: Vec<String>,

    /// A name for the resource that sign-in screens show.
    #[tsify(optional)]
    pub resource_name: Option<String>,
}

impl From<McpOAuth> for rumble_core::McpOAuth {
    fn from(McpOAuth { resource, authorization_servers, scopes_supported, resource_name }: McpOAuth) -> Self {
        Self { resource, authorization_servers, scopes_supported, resource_name }
    }
}

/// Where the feed reads from and how often.
#[derive(Deserialize, Serialize, Tsify)]
#[serde(rename_all = "camelCase", default)]
pub struct ChangeFeed {
    /// The replication slot, created when missing (default `rumble_changes`).
    pub slot: String,

    /// Milliseconds between reads (default 500).
    pub interval_ms: f64,

    /// The schema of the tables (default: the connection's current schema).
    #[tsify(optional)]
    pub schema: Option<String>,
}

impl Default for ChangeFeed {
    fn default() -> Self {
        let change_feed::ChangeFeed { slot, interval, schema } = Default::default();
        Self { slot, interval_ms: interval.as_secs_f64() * 1000.0, schema }
    }
}

impl From<ChangeFeed> for change_feed::ChangeFeed {
    fn from(ChangeFeed { slot, interval_ms, schema }: ChangeFeed) -> Self {
        // too short a time becomes the shortest the feed allows
        Self { slot, interval: duration(interval_ms / 1000.0).unwrap_or_default(), schema }
    }
}

/// One tool call over MCP, for an audit log (see `onMcpCall`).
#[derive(Serialize, Tsify)]
pub struct McpCall {
    /// The tool, i.e. the root field.
    pub tool: String,

    /// The arguments as the agent sent them.
    #[tsify(type = "unknown")]
    pub arguments: serde_json::Value,

    /// `done` or `failed`.
    #[tsify(type = "\"done\" | \"failed\"")]
    pub outcome: &'static str,

    /// What failed, for `failed`.
    #[tsify(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl From<rumble_core::McpCall> for McpCall {
    fn from(rumble_core::McpCall { tool, arguments, error }: rumble_core::McpCall) -> Self {
        Self { tool, arguments, outcome: if error.is_some() { "failed" } else { "done" }, error }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn options(json: serde_json::Value) -> Options {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn toggles_are_flags_or_options() {
        assert_eq!(Toggle::<Search>::On(true).options().map(|s| s.threshold), Some(None));
        assert!(Toggle::<Search>::On(false).options().is_none());

        let on = options(json!({ "search": { "threshold": 0.4 } })).search.unwrap();
        assert_eq!(on.options().unwrap().threshold, Some(0.4));
        assert!(serde_json::from_value::<Options>(json!({ "search": 1 })).is_err());
    }

    #[test]
    fn what_is_left_out_is_the_engines_default() {
        let limits = options(json!({ "limits": { "maxDepth": 3, "maxAliases": null } })).limits.unwrap();
        let limits = rumble_core::Limits::from(limits);
        assert_eq!((limits.max_depth, limits.max_aliases, limits.max_tokens), (Some(3), None, Some(1000)));
        assert_eq!(limits.query_timeout, Some(Duration::from_secs(30)));

        let rest = options(json!({ "rest": { "relationDepth": 1 } })).rest.and_then(Toggle::options).unwrap();
        assert_eq!((rest.base_path.as_str(), rest.relation_depth), ("/api", 1));

        let feed = options(json!({ "changeFeed": { "slot": "mine" } })).change_feed.and_then(Toggle::options);
        let feed = change_feed::ChangeFeed::from(feed.unwrap());
        assert_eq!((feed.slot.as_str(), feed.interval), ("mine", Duration::from_millis(500)));
    }

    #[test]
    fn times_of_zero_and_less_mean_none() {
        assert_eq!(duration(1.5), Some(Duration::from_millis(1500)));
        assert_eq!((duration(0.0), duration(-5.0), duration(f64::NAN)), (None, None, None));
    }
}
