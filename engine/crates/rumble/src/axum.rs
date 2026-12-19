//! Serving with axum (feature `axum`): one router for GraphQL over HTTP,
//! server-sent events, WebSockets, GraphiQL and the REST routes.
//!
//! ```ignore
//! let app = axum::Router::new().nest(
//!     "/graphql",
//!     rumble::axum::router(rumble, |req: rumble::axum::RequestHead| async move {
//!         Ok(Me { id: user_from(&req.headers)? })
//!     }),
//! );
//! ```

use std::future::Future;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, State};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures_util::{SinkExt, StreamExt};

use crate::{ws, Ctx, Error, HttpRequest, Rumble};

/// What the context function sees of a request. For a WebSocket it is the
/// upgrade request, with what the client sent on connecting.
#[derive(Debug, Clone)]
pub struct RequestHead {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
    /// The payload of the WebSocket `connection_init` message.
    pub connection_params: Option<serde_json::Value>,
    /// The request came over MCP: an AI agent calls. Put it into your
    /// context if your rules should treat agents differently.
    pub mcp: bool,
}

type ContextFn = Arc<dyn Fn(RequestHead) -> crate::BoxFuture<Result<Ctx, Error>> + Send + Sync>;

#[derive(Clone)]
struct AppState {
    rumble: Rumble,
    context: ContextFn,
}

/// A router answering every path below where it is mounted. `context`
/// builds your request context type `C` from the request.
pub fn router<C, F, Fut>(rumble: Rumble, context: F) -> Router
where
    C: Send + Sync + 'static,
    F: Fn(RequestHead) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<C, Error>> + Send + 'static,
{
    let context: ContextFn = Arc::new(move |head| {
        let fut = context(head);
        Box::pin(async move { fut.await.map(|c| Arc::new(c) as Ctx) })
    });
    let state = AppState { rumble, context };
    Router::new().fallback(handle).with_state(state)
}

async fn handle(State(state): State<AppState>, request: Request<Body>) -> Response {
    let (mut parts, body) = request.into_parts();
    let head = RequestHead {
        method: parts.method.clone(),
        uri: parts.uri.clone(),
        headers: parts.headers.clone(),
        connection_params: None,
        mcp: state.rumble.http_config().mcp.as_ref().is_some_and(|m| crate::mcp::is_mcp_path(m, &parts.uri.to_string())),
    };
    let wants_ws = ws::accepts(parts.headers.get("sec-websocket-protocol").and_then(|v| v.to_str().ok()));
    if wants_ws {
        let header = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok());
        if !state.rumble.websocket_origin_allowed(header("origin"), header("host")) {
            return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
        }
        if let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
            let limit = state.rumble.limits().max_body_bytes;
            return upgrade
                .max_message_size(limit.unwrap_or(usize::MAX))
                .protocols([ws::PROTOCOL])
                .on_upgrade(move |socket| serve_socket(state, head, socket));
        }
    }

    let limit = state.rumble.limits().max_body_bytes.unwrap_or(usize::MAX);
    let body = match axum::body::to_bytes(body, limit).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response(),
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
    let context = state.context.clone();
    let response = state
        .rumble
        .handle(request, move |_| context(head.clone()))
        .await;
    let mut out = match response.body {
        crate::Body::Bytes(bytes) => Response::new(Body::from(bytes)),
        crate::Body::Stream(stream) => {
            Response::new(Body::from_stream(stream.map(|chunk| Ok::<_, std::convert::Infallible>(Bytes::from(chunk)))))
        }
    };
    *out.status_mut() = StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    for (k, v) in response.headers {
        if let (Ok(k), Ok(v)) = (axum::http::HeaderName::try_from(k), HeaderValue::try_from(v)) {
            out.headers_mut().append(k, v);
        }
    }
    out
}

async fn serve_socket(state: AppState, head: RequestHead, socket: WebSocket) {
    let (mut sink, mut source) = socket.split();
    let (tx, rx) = futures_channel::mpsc::unbounded::<String>();
    let context = state.context.clone();
    let mut out = state.rumble.websocket(rx, move |params| {
        let mut head = head.clone();
        head.connection_params = Some(params);
        context(head)
    });
    let reader = async move {
        while let Some(Ok(message)) = source.next().await {
            match message {
                Message::Text(text) => {
                    if tx.unbounded_send(text.to_string()).is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    };
    let writer = async move {
        while let Some(message) = out.next().await {
            let message = match message {
                ws::WsOutput::Text(text) => Message::Text(text.into()),
                ws::WsOutput::Close(code, reason) => {
                    let _ = sink
                        .send(Message::Close(Some(axum::extract::ws::CloseFrame { code, reason: reason.into() })))
                        .await;
                    break;
                }
            };
            if sink.send(message).await.is_err() {
                break;
            }
        }
    };
    // the socket ends when either side does
    futures_util::future::select(Box::pin(reader), Box::pin(writer)).await;
}
