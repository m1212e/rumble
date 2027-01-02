//! Serving with axum (feature `axum`): one router for GraphQL over HTTP,
//! server-sent events, WebSockets, GraphiQL and the REST routes.
//!
//! ```ignore
//! let app = axum::Router::new().nest("/graphql", rumble::axum::router(r));
//! ```

use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::engine::{Engine, ws};
use axum::Router;
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, State};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_channel::mpsc;
use futures_util::future::select;
use futures_util::{SinkExt, StreamExt, stream};

use crate::Rumble;
use crate::tower::Service;

pub use crate::RequestHead;

/// Messages of a client that wait for the engine; the socket reads no more
/// until it takes one.
const WAITING_MESSAGES: usize = 16;

/// How often a socket is pinged. One whose client was silent since the last
/// ping is ended: the client may be gone without having closed it.
const PING_EVERY: Duration = Duration::from_secs(30);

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
    let context = move |params| {
        let mut head = head.clone();
        head.connection_params = Some(params);
        context(head)
    };

    let out = engine.websocket_choosing(incoming, context, Some(service.rumble.choose()));

    // opening it counts
    let heard = AtomicBool::new(true);
    let (pings, to_ping) = mpsc::channel(1);

    let reader = async {
        while let Some(Ok(message)) = source.next().await {
            heard.store(true, Ordering::Relaxed);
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
        let mut out = stream::select(out.map(message), to_ping);
        while let Some(message) = out.next().await {
            let is_last = matches!(message, Message::Close(_));
            if sink.send(message).await.is_err() || is_last {
                break;
            }
        }
    };

    // the socket ends when either side does
    select(select(pin!(reader), pin!(writer)), pin!(keep_alive(&heard, pings))).await;
}

fn message(out: ws::WsOutput) -> Message {
    match out {
        ws::WsOutput::Text(text) => Message::Text(text.into()),
        ws::WsOutput::Close(code, reason) => Message::Close(Some(CloseFrame { code, reason: reason.into() })),
    }
}

/// Sends `pings`, and returns when nothing was `heard` since the last one.
async fn keep_alive(heard: &AtomicBool, mut pings: mpsc::Sender<Message>) {
    loop {
        tokio::time::sleep(PING_EVERY).await;
        if !heard.swap(false, Ordering::Relaxed) {
            return;
        }

        // one that still waits to be sent is enough
        let _ = pings.try_send(Message::Ping(Default::default()));
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::{Instant, sleep};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_socket_ends_when_its_client_is_gone() {
        let start = Instant::now();
        let heard = AtomicBool::new(true);
        let (pings, mut sent) = mpsc::channel(1);

        let client = async {
            // it answers two pings, and vanishes
            for _ in 0..2 {
                assert!(matches!(sent.next().await, Some(Message::Ping(_))));
                sleep(Duration::from_secs(1)).await;
                heard.store(true, Ordering::Relaxed);
            }

            std::future::pending::<()>().await
        };

        select(pin!(client), pin!(keep_alive(&heard, pings))).await;
        assert_eq!(start.elapsed(), 4 * PING_EVERY);
    }
}
