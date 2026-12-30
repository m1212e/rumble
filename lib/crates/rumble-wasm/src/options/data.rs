//! The options of `rumble()` that are plain data, as users of the TypeScript
//! package write them, and what they are to the engine. The TypeScript types
//! are generated from these structs, comments included.

use std::marker::PhantomData;
use std::time::Duration;

use rumble::engine::change_feed::ChangeFeed;
use rumble::engine::{Builder, Cors, DEFAULT_LIMIT, Limits, McpConfig, RestConfig, Search, SharedReads};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use tsify::Tsify;

/// The engine-wide options of `rumble({...})`.
#[derive(Default, Deserialize, Serialize, Tsify)]
#[serde(rename_all = "camelCase", default)]
pub struct Options {
    /// The most rows a list returns to a client, whatever it asks for, also
    /// within other rows. The `limit` of a rule takes its place, and `null`
    /// lifts it. `guarded.findMany` stops there as well, unless it asks for more.
    ///
    /// @default 100
    #[serde(default = "default_limit")]
    #[tsify(optional, type = "number | null")]
    pub default_limit: Option<i64>,

    /// Fuzzy search (Postgres pg_trgm): list queries and relations get a
    /// `search: { term, fields }` argument, results come closest first. The
    /// extension is installed at the start if it is missing. A search reads
    /// the whole table unless its columns have a trigram index.
    ///
    /// @default false
    #[tsify(optional)]
    pub search: Option<Toggle<Search>>,

    /// Shows how the API is built: serves GraphiQL, the OpenAPI document and
    /// its explorer to browsers, answers introspection, and suggests names in
    /// errors.
    ///
    /// @default process.env.NODE_ENV === "development"
    #[tsify(optional)]
    pub api_docs: Option<bool>,

    /// Shows clients the messages of internal errors, which can hold SQL and
    /// secrets, in place of "Unexpected error.".
    ///
    /// @default process.env.NODE_ENV === "development"
    #[tsify(optional)]
    pub expose_errors: Option<bool>,

    /// What requests may ask for, and how long they may take. With
    /// `NODE_ENV === "development"` those on documents (`maxDepth`,
    /// `maxComplexity`, `maxDirectives`, `maxAliases`, `maxRows`, `maxResponseBytes`, `maxDocumentBytes`)
    /// only apply if you set them. A warning tells of what production would refuse.
    #[tsify(optional)]
    pub limits: Option<Limits>,

    /// The `limits` without what development leaves out.
    #[serde(skip)]
    #[tsify(skip)]
    pub production_limits: Option<Limits>,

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

    /// Warns when a table has no index to find the rows of a relation by.
    /// Postgres makes none for a foreign key by itself, and then reads the
    /// whole table for each row whose related ones are asked for. Warns as
    /// well of searched columns without a trigram index. Asks the database once, after the schema is built (default true).
    #[tsify(optional)]
    pub missing_index_warnings: Option<bool>,

    /// Which reads go to the database together. `false` sends each on its own.
    ///
    /// @default true
    #[tsify(optional)]
    pub shared_reads: Option<Toggle<SharedReads>>,

    /// Follows writes made outside rumble (other services, migrations,
    /// psql) through Postgres logical decoding, so query subscriptions see them
    /// without announcing them by hand. Needs `wal_level = logical`. Off by
    /// default.
    #[tsify(optional)]
    pub change_feed: Option<Toggle<ChangeFeed>>,
}

fn default_limit() -> Option<i64> {
    Some(DEFAULT_LIMIT)
}

/// What the options leave out is open in development: the docs, the messages of
/// internal errors, and how much a document may ask for.
pub(super) fn add_development_defaults(options: &mut serde_json::Map<String, serde_json::Value>) {
    for name in ["apiDocs", "exposeErrors"] {
        options.entry(name).or_insert(true.into());
    }

    let limits = options.entry("limits").or_insert_with(|| serde_json::json!({}));
    if let Some(limits) = limits.as_object_mut() {
        for name in [
            "maxDepth",
            "maxComplexity",
            "maxDirectives",
            "maxAliases",
            "maxRows",
            "maxResponseBytes",
            "maxDocumentBytes",
        ] {
            limits.entry(name).or_insert_with(Default::default);
        }
    }
}

impl Options {
    pub fn apply(self, b: &mut Builder) {
        b.default_limit = self.default_limit;
        if let Some(search) = self.search {
            b.schema.search = search.options();
        }

        b.schema.limits = self.limits.unwrap_or_default();
        b.production_limits = self.production_limits;

        b.http.cors = self.cors;
        b.http.compression = self.compression.unwrap_or(true);
        b.http.rest = self.rest.and_then(Toggle::options);
        b.http.mcp = self.mcp.and_then(Toggle::options);

        b.max_subscription_lifetime = self.max_subscription_lifetime_seconds.and_then(duration);
        if let Some(ms) = self.subscription_debounce_ms {
            b.subscription_debounce = duration(ms / 1000.0);
        }

        b.multiplex_subscriptions = self.multiplex_subscriptions.unwrap_or(true);
        b.shared_reads = self.shared_reads.unwrap_or(Toggle::On(true)).options();
        b.missing_index_warnings = self.missing_index_warnings.unwrap_or(true);
        b.change_feed = self.change_feed.and_then(Toggle::options);

        b.schema.api_docs = self.api_docs == Some(true);
        b.schema.errors.mask = self.expose_errors != Some(true);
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

impl From<rumble::engine::McpCall> for McpCall {
    fn from(rumble::engine::McpCall { tool, arguments, error }: rumble::engine::McpCall) -> Self {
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
        assert_eq!((limits.max_depth, limits.max_aliases, limits.max_document_bytes), (Some(3), None, Some(16 * 1024)));
        assert_eq!(limits.query_timeout, Some(Duration::from_secs(30)));

        let rest = options(json!({ "rest": { "relationDepth": 1 } })).rest.and_then(Toggle::options).unwrap();
        assert_eq!((rest.base_path.as_str(), rest.relation_depth), ("/api", 1));

        let feed = options(json!({ "changeFeed": { "slot": "mine" } })).change_feed.and_then(Toggle::options);
        let feed = feed.unwrap();
        assert_eq!((feed.slot.as_str(), feed.interval), ("mine", Duration::from_millis(500)));
    }

    #[test]
    fn development_opens_what_is_not_set() {
        let read = |mut given: serde_json::Value| {
            add_development_defaults(given.as_object_mut().unwrap());
            options(given)
        };

        let open = read(json!({}));
        let limits = open.limits.unwrap();
        assert_eq!((open.api_docs, open.expose_errors), (Some(true), Some(true)));
        assert_eq!(format!("{limits:?}"), format!("{:?}", Limits::development()), "the same as Rust's");

        let set = read(json!({ "apiDocs": false, "limits": { "maxDepth": 3 } }));
        let limits = set.limits.unwrap();
        assert_eq!((set.api_docs, set.expose_errors), (Some(false), Some(true)));
        assert_eq!((limits.max_depth, limits.max_aliases), (Some(3), None));
    }

    #[test]
    fn times_of_zero_and_less_mean_none() {
        assert_eq!(duration(1.5), Some(Duration::from_millis(1500)));
        assert_eq!((duration(0.0), duration(-5.0), duration(f64::NAN)), (None, None, None));
    }
}
