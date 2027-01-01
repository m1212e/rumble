//! A `tower::Service` (feature `tower`): plain `http` requests in, `http`
//! responses out, for hyper, tonic, axum or any tower stack. Serves GraphQL
//! over HTTP, server-sent events, GraphiQL, REST and MCP. WebSockets need the
//! server's upgrade mechanism, so they live in the axum router.
//!
//! ```ignore
//! let service = rumble::tower::service(r);
//! // e.g. hyper: hyper_util::service::TowerToHyperService::new(service)
//! ```

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::engine::{Body, Engine, HttpRequest, HttpResponse};
use bytes::Bytes;
use futures_util::StreamExt;
use http::{HeaderName, HeaderValue, Request, Response, StatusCode};
use http_body::{Body as HttpBody, Frame};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited, StreamBody};

use crate::{Error, Rumble};

pub use crate::RequestHead;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The response body: whole, or a stream of server-sent events.
pub type ResponseBody = http_body_util::combinators::UnsyncBoxBody<Bytes, Infallible>;

/// Serves a rumble instance.
#[derive(Clone)]
pub struct Service {
    pub(crate) rumble: Rumble,
}

/// A service answering every path; nest it where the API should live. The
/// request context comes from the instance's `context` option.
///
/// ```ignore
/// let service = rumble::tower::service(r);
/// ```
pub fn service(rumble: Rumble) -> Service {
    Service { rumble }
}

impl Service {
    /// The engine, built on the first request.
    pub(crate) fn engine(&self) -> Result<Engine, Error> {
        self.rumble.try_engine()
    }

    pub(crate) fn head(&self, engine: &Engine, parts: &http::request::Parts) -> RequestHead {
        RequestHead {
            method: parts.method.clone(),
            uri: parts.uri.clone(),
            headers: parts.headers.clone(),
            extensions: parts.extensions.clone(),
            connection_params: None,
            mcp: engine.http_config().is_mcp(&parts.uri.to_string()),
        }
    }

    /// Answers one request.
    pub async fn call<B>(&self, request: Request<B>) -> Response<ResponseBody>
    where
        B: HttpBody,
        B::Error: Into<BoxError>,
    {
        let engine = match self.engine() {
            Ok(engine) => engine,
            Err(e) => {
                tracing::error!(error = %e, "building the schema failed");
                return plain(StatusCode::INTERNAL_SERVER_ERROR, "the API is misconfigured");
            }
        };

        let (parts, body) = request.into_parts();
        let head = self.head(&engine, &parts);
        let limit = engine.limits().max_body_bytes.unwrap_or(usize::MAX);
        let body = match Limited::new(body, limit).collect().await {
            Ok(b) => b.to_bytes(),
            Err(e) if e.is::<LengthLimitError>() => {
                return plain(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
            }
            Err(_) => return plain(StatusCode::BAD_REQUEST, "the request body could not be read"),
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

        let engine = match self.rumble.engine_for_http(&request).await {
            Ok(engine) => engine,
            Err(e) => {
                let status = e.code().map_or(500, crate::ErrorCode::status);
                let message = if status == 500 { "Unexpected error." } else { e.message() };
                if status == 500 {
                    tracing::error!(error = %e, "the API for this request could not be built");
                }

                return into_http(HttpResponse::error(status, message));
            }
        };

        let context = self.rumble.context_fn();
        let response = engine.handle(request, move |_| context(head.clone())).await;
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

pub(crate) fn into_http(response: HttpResponse) -> Response<ResponseBody> {
    let body = match response.body {
        Body::Bytes(bytes) => Full::new(Bytes::from(bytes)).boxed_unsync(),
        Body::Stream(stream) => StreamBody::new(stream.map(|chunk| Ok(Frame::data(Bytes::from(chunk))))).boxed_unsync(),
    };

    let mut out = Response::new(body);
    *out.status_mut() = StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

    for (k, v) in response.headers {
        if let (Ok(k), Ok(v)) = (HeaderName::try_from(k), HeaderValue::try_from(v)) {
            out.headers_mut().append(k, v);
        }
    }

    out
}
