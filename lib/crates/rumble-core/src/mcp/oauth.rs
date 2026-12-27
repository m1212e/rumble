//! The endpoint as an OAuth 2.1 protected resource (RFC 9728).

use serde_json::json;

use crate::Engine;
use crate::http::url::{origin, path};
use crate::http::{HttpRequest, HttpResponse};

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

    /// The protected resource metadata document.
    fn metadata(&self) -> HttpResponse {
        let mut doc = json!({
            "resource": self.resource,
            "authorization_servers": self.authorization_servers,
            "bearer_methods_supported": ["header"],
        });

        if !self.scopes_supported.is_empty() {
            doc["scopes_supported"] = json!(self.scopes_supported);
        }

        if let Some(name) = &self.resource_name {
            doc["resource_name"] = json!(name);
        }

        // any client may read it, browsers included
        HttpResponse::new(200, "application/json", doc.to_string())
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
