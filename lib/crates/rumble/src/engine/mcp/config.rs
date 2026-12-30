//! The options of the endpoint.

use super::McpOAuth;
use crate::engine::http::url::path;

/// The MCP endpoint.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "typescript",
    derive(serde::Deserialize, serde::Serialize, tsify::Tsify),
    serde(rename_all = "camelCase", default)
)]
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
    #[cfg_attr(feature = "typescript", tsify(optional))]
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
    /// or mark its callers as AI (`is_ai` in Rust, `isAI` in TypeScript),
    /// so what is hidden from AI stays hidden there.
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub oauth: Option<McpOAuth>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            path: "/mcp".into(),
            mutations: false,
            relation_depth: 1,
            name: "rumble".into(),
            version: "1.0.0".into(),
            instructions: None,
            allowed_origins: vec![],
            oauth: None,
        }
    }
}

impl McpConfig {
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    /// Offers mutation fields as tools too.
    pub fn mutations(mut self) -> Self {
        self.mutations = true;
        self
    }

    pub fn relation_depth(mut self, depth: usize) -> Self {
        self.relation_depth = depth;
        self
    }

    pub fn name(mut self, name: impl Into<String>, version: impl Into<String>) -> Self {
        self.name = name.into();
        self.version = version.into();
        self
    }

    pub fn instructions(mut self, text: impl Into<String>) -> Self {
        self.instructions = Some(text.into());
        self
    }

    pub fn allowed_origins<S: Into<String>>(mut self, origins: impl IntoIterator<Item = S>) -> Self {
        self.allowed_origins = origins.into_iter().map(Into::into).collect();
        self
    }

    /// Whether `url` addresses the endpoint.
    pub(crate) fn at(&self, url: &str) -> bool {
        path(url).trim_end_matches('/') == self.path.trim_end_matches('/')
    }
}
