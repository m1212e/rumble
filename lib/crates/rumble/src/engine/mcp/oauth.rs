//! The endpoint as an OAuth 2.1 protected resource (RFC 9728).

use serde::Serialize;

use crate::engine::Engine;
use crate::engine::http::url::{origin, path};
use crate::engine::http::{HttpRequest, HttpResponse};

/// The endpoint as an OAuth protected resource.
#[derive(Clone, Debug, Default)]
#[cfg_attr(
    feature = "typescript",
    derive(serde::Deserialize, serde::Serialize, tsify::Tsify),
    serde(rename_all = "camelCase", default)
)]
pub struct McpOAuth {
    /// The endpoint's public URL, which tokens must be issued for, e.g.
    /// `https://app.example.org/mcp`.
    pub resource: String,

    /// Issuer URLs of the authorization servers that sign callers in.
    pub authorization_servers: Vec<String>,

    /// Scopes clients may ask for.
    pub scopes_supported: Vec<String>,

    /// A name for the resource that sign-in screens show.
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub resource_name: Option<String>,
}

/// The protected resource metadata document.
#[derive(Serialize)]
struct Metadata<'a> {
    resource: &'a str,
    authorization_servers: &'a [String],
    bearer_methods_supported: [&'a str; 1],

    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    scopes_supported: &'a [String],

    #[serde(skip_serializing_if = "Option::is_none")]
    resource_name: Option<&'a str>,
}

impl McpOAuth {
    /// Where the metadata is served: the well-known prefix before the
    /// resource's path (`/.well-known/oauth-protected-resource/mcp`).
    pub fn metadata_path(&self) -> String {
        format!("/.well-known/oauth-protected-resource{}", path(&self.resource).trim_end_matches('/'))
    }

    fn metadata_url(&self) -> String {
        format!("{}{}", origin(&self.resource), self.metadata_path())
    }

    /// The `WWW-Authenticate` header of a 401, pointing clients at the metadata.
    fn challenge(&self) -> (String, String) {
        ("www-authenticate".into(), format!("Bearer resource_metadata=\"{}\"", self.metadata_url()))
    }

    fn metadata(&self) -> HttpResponse {
        let metadata = Metadata {
            resource: &self.resource,
            authorization_servers: &self.authorization_servers,
            bearer_methods_supported: ["header"],
            scopes_supported: &self.scopes_supported,
            resource_name: self.resource_name.as_deref(),
        };

        // any client may read it, browsers included
        HttpResponse::new(200, "application/json", serde_json::to_vec(&metadata).expect("metadata is plain JSON"))
            .with_header("cache-control", "max-age=3600")
            .with_header("access-control-allow-origin", "*")
    }

    /// Asks the client to sign in: an answer of 401 gets the challenge.
    pub(super) fn challenged(&self, mut response: HttpResponse) -> HttpResponse {
        if response.status == 401 {
            response.headers.push(self.challenge());
        }

        response
    }
}

/// Whether a request carries a bearer token at all.
pub(super) fn has_bearer(request: &HttpRequest) -> bool {
    let credentials = request.header("authorization").and_then(|header| header.split_once(' '));
    credentials.is_some_and(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty())
}

impl Engine {
    /// The metadata of the endpoint, for a request to its well-known path.
    pub(crate) fn oauth_metadata(&self, request: &HttpRequest) -> Option<HttpResponse> {
        let oauth = self.http.mcp.as_ref()?.oauth.as_ref()?;
        let asked = request.is("GET") && path(&request.url).trim_end_matches('/') == oauth.metadata_path();
        asked.then(|| oauth.metadata())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_bearer_tokens() {
        let request =
            |value: &str| HttpRequest { headers: vec![("Authorization".into(), value.into())], ..Default::default() };

        assert!(has_bearer(&request("Bearer abc")) && has_bearer(&request("bearer abc")));
        for other in ["", "Bearer", "Bearer ", "Basic abc", "tökené abc", "bearerü"] {
            assert!(!has_bearer(&request(other)), "{other}");
        }

        assert!(!has_bearer(&HttpRequest::default()));
    }
}
