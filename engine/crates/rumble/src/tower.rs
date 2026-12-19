//! A `tower::Service` (feature `tower`): plain `http` requests in, `http`
//! responses out, for hyper, tonic, axum or any tower stack. Serves GraphQL
//! over HTTP, server-sent events, GraphiQL, REST and MCP. WebSockets need the
//! server's upgrade mechanism, so they live in the axum router.
//!
//! ```ignore
//! let service = rumble::tower::service(rumble, |req: rumble::tower::RequestHead| async move {
//!     Ok(Me { id: user_from(&req.headers)? })
//! });
//! // e.g. hyper: hyper_util::service::TowerToHyperService::new(service)
//! ```

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::StreamExt;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body::{Body as HttpBody, Frame};
use http_body_util::{BodyExt, Full, Limited, StreamBody};

use crate::{Ctx, Error, HttpRequest, Rumble};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The response body: whole, or a stream of server-sent events.
pub type ResponseBody = http_body_util::combinators::UnsyncBoxBody<Bytes, Infallible>;

/// What the context function sees of a request. For a WebSocket it is the
/// upgrade request, with what the client sent on connecting.
#[derive(Debug, Clone)]
pub struct RequestHead {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
    /// What middleware put on the request (e.g. the signed-in user).
    pub extensions: http::Extensions,
    /// The payload of the WebSocket `connection_init` message.
    pub connection_params: Option<serde_json::Value>,
    /// The request came over MCP: an AI agent calls. Put it into your
    /// context if your rules should treat agents differently.
    pub mcp: bool,
}

pub(crate) type ContextFn =
    Arc<dyn Fn(RequestHead) -> crate::BoxFuture<Result<Ctx, Error>> + Send + Sync>;

/// Serves rumble. `context` builds your request context type `C`.
#[derive(Clone)]
pub struct Service {
    pub(crate) rumble: Rumble,
    pub(crate) context: ContextFn,
}

/// A service answering every path; nest it where the API should live.
pub fn service<C, F, Fut>(rumble: Rumble, context: F) -> Service
where
    C: Send + Sync + 'static,
    F: Fn(RequestHead) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<C, Error>> + Send + 'static,
{
    let context: ContextFn = Arc::new(move |head| {
        let fut = context(head);
        Box::pin(async move { fut.await.map(|c| Arc::new(c) as Ctx) })
    });
    Service { rumble, context }
}

impl Service {
    pub(crate) fn head(&self, parts: &http::request::Parts) -> RequestHead {
        let mcp = self.rumble.http_config().mcp.as_ref();
        RequestHead {
            method: parts.method.clone(),
            uri: parts.uri.clone(),
            headers: parts.headers.clone(),
            extensions: parts.extensions.clone(),
            connection_params: None,
            mcp: mcp.is_some_and(|m| crate::mcp::is_mcp_path(m, &parts.uri.to_string())),
        }
    }

    /// Answers one request.
    pub async fn call<B>(&self, request: Request<B>) -> Response<ResponseBody>
    where
        B: HttpBody,
        B::Error: Into<BoxError>,
    {
        let (parts, body) = request.into_parts();
        let head = self.head(&parts);
        let limit = self.rumble.limits().max_body_bytes.unwrap_or(usize::MAX);
        let body = match Limited::new(body, limit).collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => return plain(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
        };
        let request = HttpRequest {
            method: parts.method.to_string(),
            url: parts.uri.to_string(),
            headers: parts
                .headers
                .iter()
                .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
                .collect(),
            body: body.to_vec(),
        };
        let context = self.context.clone();
        let response = self
            .rumble
            .handle(request, move |_| context(head.clone()))
            .await;
        into_http(response)
    }
}

impl<B> tower_service::Service<Request<B>> for Service
where
    B: HttpBody + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
{
    type Response = Response<ResponseBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        let this = self.clone();
        Box::pin(async move { Ok(Service::call(&this, request).await) })
    }
}

fn plain(status: StatusCode, text: &'static str) -> Response<ResponseBody> {
    let mut out = Response::new(Full::new(Bytes::from_static(text.as_bytes())).boxed_unsync());
    *out.status_mut() = status;
    out
}

pub(crate) fn into_http(response: crate::HttpResponse) -> Response<ResponseBody> {
    let body = match response.body {
        crate::Body::Bytes(bytes) => Full::new(Bytes::from(bytes)).boxed_unsync(),
        crate::Body::Stream(stream) => {
            StreamBody::new(stream.map(|chunk| Ok(Frame::data(Bytes::from(chunk))))).boxed_unsync()
        }
    };
    let mut out = Response::new(body);
    *out.status_mut() =
        StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    for (k, v) in response.headers {
        if let (Ok(k), Ok(v)) = (HeaderName::try_from(k), HeaderValue::try_from(v)) {
            out.headers_mut().append(k, v);
        }
    }
    out
}
