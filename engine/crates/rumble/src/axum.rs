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

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, State};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};

use crate::tower::Service;
use crate::{Error, Rumble, ws};

pub use crate::tower::RequestHead;

/// A router answering every path below where it is mounted. `context`
/// builds your request context type `C` from the request. It is the
/// [`crate::tower::Service`] plus WebSockets.
pub fn router<C, F, Fut>(rumble: Rumble, context: F) -> Router
where
    C: Send + Sync + 'static,
    F: Fn(RequestHead) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<C, Error>> + Send + 'static,
{
    Router::new()
        .fallback(handle)
        .with_state(crate::tower::service(rumble, context))
}

async fn handle(State(service): State<Service>, request: Request<Body>) -> Response {
    let (mut parts, body) = request.into_parts();
    if ws::accepts(
        parts
            .headers
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok()),
    ) {
        let header = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok());
        if !service
            .rumble
            .websocket_origin_allowed(header("origin"), header("host"))
        {
            return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
        }
        let head = service.head(&parts);
        if let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &service).await {
            let limit = service.rumble.limits().max_body_bytes;
            return upgrade
                .max_message_size(limit.unwrap_or(usize::MAX))
                .protocols([ws::PROTOCOL])
                .on_upgrade(move |socket| serve_socket(service, head, socket));
        }
    }
    service
        .call(Request::from_parts(parts, body))
        .await
        .map(Body::new)
}

async fn serve_socket(state: Service, head: RequestHead, socket: WebSocket) {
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
                        .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                            code,
                            reason: reason.into(),
                        })))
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
