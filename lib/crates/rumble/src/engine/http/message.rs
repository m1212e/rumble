//! Requests and responses, which hosts turn theirs into and back.

use std::fmt;

use futures_util::stream::BoxStream;
use serde::de::DeserializeOwned;
use serde_json::{Value as Json, json};

use crate::engine::ui;

pub(super) const JSON: &str = "application/json; charset=utf-8";

#[derive(Clone, Debug, Default)]
pub struct HttpRequest {
    pub method: String,

    /// Path and query string, or a full URL.
    pub url: String,

    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Whether the request has this method, in whatever case.
    pub(crate) fn is(&self, method: &str) -> bool {
        self.method.eq_ignore_ascii_case(method)
    }

    /// Whether the client named this media type in its `accept` header.
    pub(crate) fn accepts(&self, media_type: &str) -> bool {
        self.header("accept").is_some_and(|accept| accept.contains(media_type))
    }

    /// The JSON body, or the answer to one that can't be read.
    pub(crate) fn json<T: DeserializeOwned>(&self) -> Result<T, HttpResponse> {
        serde_json::from_slice(&self.body).map_err(|e| HttpResponse::error(400, format!("invalid request body: {e}")))
    }

    /// The length of the body, as far as the client told it.
    pub fn declared_length(&self) -> Option<usize> {
        self.header("content-length")?.trim().parse().ok()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

/// A response body: whole, or a stream of server-sent events for
/// subscriptions, sent as it comes.
pub enum Body {
    Bytes(Vec<u8>),
    Stream(BoxStream<'static, Vec<u8>>),
}

impl Body {
    /// The whole body; `None` for a stream.
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Body::Bytes(b) => Some(b),
            Body::Stream(_) => None,
        }
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Body::Bytes(b) => write!(f, "Body::Bytes({})", String::from_utf8_lossy(b)),
            Body::Stream(_) => write!(f, "Body::Stream"),
        }
    }
}

impl HttpResponse {
    pub(crate) fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self { status, headers: vec![("content-type".into(), content_type.into())], body: Body::Bytes(body.into()) }
    }

    pub(crate) fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub(crate) fn json(status: u16, body: &Json) -> Self {
        Self::new(status, JSON, body.to_string())
    }

    /// A page, which may only load this server's files and can't be framed.
    pub(crate) fn html(page: String) -> Self {
        Self::new(200, "text/html; charset=utf-8", page)
            .with_header("content-security-policy", ui::CSP)
            .with_header("x-frame-options", "DENY")
            .with_header("referrer-policy", "no-referrer")
    }

    /// Adds the headers every response gets.
    pub(super) fn secured(self) -> Self {
        self.with_header("x-content-type-options", "nosniff")
    }

    /// 405 with the methods the route takes.
    pub(crate) fn method_not_allowed(message: impl Into<String>, allow: &str) -> Self {
        Self::error(405, message).with_header("allow", allow)
    }

    /// A JSON body with one error, as GraphQL answers.
    pub(crate) fn error(status: u16, message: impl Into<String>) -> Self {
        Self::json(status, &json!({ "errors": [{ "message": message.into() }] }))
    }
}

/// Whether a content type is JSON (`application/json` or `*/*+json`),
/// by its essence: `text/plain; a=json` is not.
pub(crate) fn is_json(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else { return false };
    let essence = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    essence == "application/json" || (essence.starts_with("application/") && essence.ends_with("+json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_by_essence() {
        assert!(is_json(Some("application/json; charset=utf-8")));
        assert!(is_json(Some("application/graphql-response+json")));
        assert!(!is_json(Some("text/plain; a=json")));
        assert!(!is_json(None));
    }
}
