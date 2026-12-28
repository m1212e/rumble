//! Serving with axum (feature `axum`): one router for GraphQL over HTTP,
//! server-sent events, WebSockets, GraphiQL and the REST routes.
//!
//! ```ignore
//! let app = axum::Router::new().nest("/graphql", rumble::axum::router(r));
//! ```

use std::pin::pin;

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, State};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_channel::mpsc;
use futures_util::future::select;
use futures_util::{SinkExt, StreamExt};
use rumble_core::{Engine, ws};

use crate::Rumble;
use crate::tower::Service;

pub use crate::RequestHead;

/// Messages of a client that wait for the engine; the socket reads no more
/// until it takes one.
const WAITING_MESSAGES: usize = 16;

/// A router answering every path below where it is mounted: the
/// [`crate::tower::Service`] plus WebSockets. The request context comes
/// from the instance's `context` option.
///
/// ```ignore
/// let app = axum::Router::new().merge(rumble::axum::router(r));
/// ```
pub fn router(rumble: Rumble) -> Router {
    Router::new().fallback(handle).with_state(crate::tower::service(rumble))
}

async fn handle(State(service): State<Service>, request: Request<Body>) -> Response {
    let (mut parts, body) = request.into_parts();
    if ws::accepts(parts.headers.get("sec-websocket-protocol").and_then(|v| v.to_str().ok()))
        && let Ok(engine) = service.engine()
    {
        let header = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok());
        if !engine.websocket_origin_allowed(header("origin"), header("host")) {
            return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
        }

        let head = service.head(&engine, &parts);
        if let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &service).await {
            let limit = engine.limits().max_body_bytes;

            return upgrade
                .max_message_size(limit.unwrap_or(usize::MAX))
                .protocols([ws::PROTOCOL])
                .on_upgrade(move |socket| serve_socket(service, engine, head, socket));
        }
    }

    service.call(Request::from_parts(parts, body)).await.map(Body::new)
}

async fn serve_socket(service: Service, engine: Engine, head: RequestHead, socket: WebSocket) {
    let (mut sink, mut source) = socket.split();
    let (mut messages, incoming) = mpsc::channel::<String>(WAITING_MESSAGES);
    let context = service.rumble.context_fn();
    let mut out = engine.websocket(incoming, move |params| {
        let mut head = head.clone();
        head.connection_params = Some(params);
        context(head)
    });

    let reader = async move {
        while let Some(Ok(message)) = source.next().await {
            match message {
                Message::Text(text) => {
                    if messages.send(text.to_string()).await.is_err() {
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
                    let _ = sink.send(Message::Close(Some(CloseFrame { code, reason: reason.into() }))).await;
                    break;
                }
            };

            if sink.send(message).await.is_err() {
                break;
            }
        }
    };

    // the socket ends when either side does
    select(pin!(reader), pin!(writer)).await;
}
