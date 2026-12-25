//! The engine's options that are plain data, shared by the Rust setup
//! ([`crate::rumble()`]) and the TypeScript package, whose option types are
//! generated from these structs (feature `ts`), so the two can't drift.
//! Options that are functions (context, error reports, pubsub, telemetry)
//! stay with each host.

use std::marker::PhantomData;

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::{Builder, Cors, HttpConfig, Limits, McpConfig, RestConfig, Search};

/// `true` for the defaults, `false` for off, or the options themselves.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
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

/// The engine-wide options of `rumble({...})`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "ts", derive(tsify::Tsify))]
#[serde(rename_all = "camelCase", default)]
pub struct Options {
    /// Caps list reads that ask for no limit.
    #[cfg_attr(feature = "ts", tsify(optional, type = "number | null"))]
    pub default_limit: Option<i64>,

    /// Fuzzy search (Postgres pg_trgm): list queries and relations get a
    /// `search: { term, fields }` argument, results come closest first.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub search: Option<Toggle<Search>>,

    /// Discloses the API's structure: answers introspection, serves
    /// GraphiQL to browsers, shows internal error messages and lifts the
    /// document limits (depth, complexity, ...). The TS package defaults it to `NODE_ENV === "development"`.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub api_docs: Option<bool>,

    /// Request and document limits (see `apiDocs`).
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub limits: Option<Limits>,

    /// Which other origins may call the API. Without it no CORS headers are
    /// sent, so a cookie session is never usable cross-site.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub cors: Option<Cors>,

    /// Compresses responses over 1 KiB with gzip for clients that accept
    /// it. Turn it off when a proxy in front compresses already. Default on.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub compression: Option<bool>,

    /// Serves REST routes next to GraphQL, one per root field, described at
    /// `{basePath}/openapi.json`. `true` uses `/api`.
    ///
    /// - Queries answer `QUERY` with the arguments as a JSON body, and `GET`
    ///   with them in the query string: `QUERY /api/users`, `GET /api/user/{id}`.
    /// - Mutations answer `POST`, or the verb their name starts with:
    ///   `deleteBook(id: ID!)` is `DELETE /api/deleteBook/{id}`, likewise for
    ///   `put`, `patch` and `post`.
    /// - Related rows come as their primary key (`"author": { "id": "a1" }`),
    ///   as in SOFA, after `relationDepth` levels returned in full.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub rest: Option<Toggle<RestConfig>>,

    /// Serves the API as MCP tools for AI agents (Streamable HTTP), at
    /// `/mcp` with `true`. Every query is a tool, mutations with
    /// `mutations: true`. Calls run through the caller's abilities, and
    /// callers over MCP are AI callers.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub mcp: Option<Toggle<McpConfig>>,

    /// Ends every subscription (query subscriptions and subscription fields) after
    /// this many seconds with the error code `SUBSCRIPTION_EXPIRED`, so a
    /// client resubscribes and nothing outlives a forgotten or broken
    /// client. Off by default.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub max_subscription_lifetime_seconds: Option<f64>,

    /// How long a query subscription waits after a change before it runs again,
    /// collecting the changes that arrive meanwhile into one run (default
    /// 100). 0 runs at once.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub subscription_debounce_ms: Option<f64>,

    /// Lets query subscriptions that can't differ (same query, variables and
    /// resolved abilities, no host code reading the context) share one
    /// run per change (default true).
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub multiplex_subscriptions: Option<bool>,

    /// Follows writes made outside rumble (other services, migrations,
    /// psql) through Postgres logical decoding, so query subscriptions see them
    /// without announcing them by hand. Needs `wal_level = logical`. Off by
    /// default.
    #[cfg_attr(feature = "ts", tsify(optional))]
    pub change_feed: Option<Toggle<crate::change_feed::ChangeFeed>>,
}

impl Builder {
    /// Applies the data options.
    pub fn configure(&mut self, options: Options) {
        let api_docs = options.api_docs.unwrap_or(false);
        self.default_limit = options.default_limit;
        self.schema.search = options.search.and_then(Toggle::options);

        let limits = options.limits.unwrap_or_default();
        self.schema.limits = if api_docs { limits.lift_document_limits() } else { limits };
        self.schema.errors.mask = !api_docs;

        self.max_subscription_lifetime =
            options.max_subscription_lifetime_seconds.filter(|s| *s > 0.0).map(std::time::Duration::from_secs_f64);

        self.subscription_debounce = match options.subscription_debounce_ms {
            Some(ms) if ms <= 0.0 => None,
            Some(ms) => Some(std::time::Duration::from_secs_f64(ms / 1000.0)),
            None => Some(std::time::Duration::from_millis(100)),
        };

        self.multiplex_subscriptions = options.multiplex_subscriptions.unwrap_or(true);
        self.change_feed = options.change_feed.and_then(Toggle::options);

        let webhooks = self.http.rest.as_mut().and_then(|r| r.webhooks.take());
        self.http = HttpConfig {
            cors: options.cors,
            graphiql: api_docs,
            rest: options.rest.and_then(Toggle::options).map(|mut rest| {
                rest.webhooks = rest.webhooks.or(webhooks);
                rest
            }),
            mcp: options.mcp.and_then(Toggle::options),
            compression: options.compression.unwrap_or(true),
        };
    }
}
