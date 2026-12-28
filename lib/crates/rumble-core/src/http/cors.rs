//! Cross-origin requests: which origins may call, and the headers telling the
//! browser so.

use super::{HttpRequest, HttpResponse};

/// Which other origins may call the API.
#[derive(Clone, Debug, Default)]
#[cfg_attr(
    feature = "typescript",
    derive(serde::Deserialize, serde::Serialize, tsify::Tsify),
    serde(rename_all = "camelCase", default)
)]
pub struct Cors {
    /// Allowed origins, `*` for any (never combined with credentials). `*`
    /// covers HTTP requests only: WebSocket connections and the MCP
    /// endpoint accept listed origins (and the server's own) only, since
    /// browsers send cookies along with those whatever CORS says.
    pub origins: Vec<String>,

    /// Lets the browser send cookies and authorization headers.
    pub credentials: bool,

    /// Request headers the browser may send (default: whatever it asks for).
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub allowed_headers: Option<Vec<String>>,

    /// Seconds a preflight answer may be cached.
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub max_age: Option<u32>,
}

impl Cors {
    /// Lets these origins call the API.
    pub fn origins<S: Into<String>>(origins: impl IntoIterator<Item = S>) -> Self {
        Self { origins: origins.into_iter().map(Into::into).collect(), ..Default::default() }
    }

    /// Lets any origin call the API (without credentials).
    pub fn any() -> Self {
        Self::origins(["*"])
    }

    /// Lets the browser send cookies and authorization headers.
    pub fn credentials(mut self) -> Self {
        self.credentials = true;
        self
    }

    /// Request headers the browser may send (default: whatever it asks for).
    pub fn allowed_headers<S: Into<String>>(mut self, headers: impl IntoIterator<Item = S>) -> Self {
        self.allowed_headers = Some(headers.into_iter().map(Into::into).collect());
        self
    }

    /// Seconds a preflight answer may be cached.
    pub fn max_age(mut self, seconds: u32) -> Self {
        self.max_age = Some(seconds);
        self
    }
}

impl Cors {
    /// The headers for a request from `origin`; none when it may not call.
    pub(super) fn headers(&self, origin: &str, request: &HttpRequest) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        let mut set = |name: &str, value: String| headers.push((name.to_owned(), value));
        let listed = self.origins.iter().any(|o| o == origin);
        if listed {
            set("access-control-allow-origin", origin.to_owned());
        } else if self.origins.iter().any(|o| o == "*") {
            set("access-control-allow-origin", "*".to_owned());
        } else {
            return headers;
        }

        // `*` never goes with credentials (refused at setup, too)
        if listed && self.credentials {
            set("access-control-allow-credentials", "true".to_owned());
        }

        if !request.is("OPTIONS") {
            return headers;
        }

        set("access-control-allow-methods", "GET, POST, QUERY, PUT, PATCH, DELETE, OPTIONS".to_owned());
        let allowed = match &self.allowed_headers {
            Some(names) => Some(names.join(", ")),
            None => request.header("access-control-request-headers").map(str::to_owned),
        };

        if let Some(names) = allowed {
            set("access-control-allow-headers", names);
        }

        if let Some(seconds) = self.max_age {
            set("access-control-max-age", seconds.to_string());
        }

        headers
    }
}

impl crate::Engine {
    /// Adds the CORS headers for the origin of `request`. The MCP endpoint has
    /// origins of its own besides the API's.
    pub(super) fn allow_origin(&self, request: &HttpRequest, response: &mut HttpResponse) {
        let mcp = self.http.mcp.as_ref().filter(|mcp| mcp.at(&request.url));
        let mut cors = self.http.cors.clone();
        if let Some(mcp) = mcp
            && !mcp.allowed_origins.is_empty()
        {
            cors.get_or_insert_default().origins.extend(mcp.allowed_origins.iter().cloned());
        }

        let Some(cors) = cors else { return };
        // for every request: a cache must not give the answer of one origin, or
        // of a request without one, to another
        if cors.origins.iter().any(|o| o != "*") {
            response.headers.push(("vary".to_owned(), "Origin".to_owned()));
        }

        if let Some(origin) = request.header("origin") {
            response.headers.extend(cors.headers(origin, request));
        }
    }
}
