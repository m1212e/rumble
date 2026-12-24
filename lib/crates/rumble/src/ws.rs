//! GraphQL over WebSocket with the `graphql-transport-ws` protocol (the one
//! of the `graphql-ws` client), independent of any server framework and
//! runtime: hosts feed the text messages they receive into
//! [`Engine::websocket`] and send out what it yields.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::future::{Either, select};
use futures_util::stream::{self, AbortHandle, Abortable, BoxStream, SelectAll};
use serde_json::{Value as Json, json};

use crate::{Ctx, Engine, Error};

/// The `Sec-WebSocket-Protocol` this module speaks.
pub const PROTOCOL: &str = "graphql-transport-ws";

/// What the host sends to the client.
#[derive(Debug, Clone, PartialEq)]
pub enum WsOutput {
    Text(String),

    /// Close the socket with this code and reason.
    Close(u16, String),
}

/// Whether a client offering `header` (its `Sec-WebSocket-Protocol`) speaks
/// the protocol; answer the upgrade with [`PROTOCOL`] if so.
pub fn accepts(header: Option<&str>) -> bool {
    header.is_some_and(|h| h.split(',').any(|p| p.trim() == PROTOCOL))
}

impl Engine {
    /// Whether a browser at `origin` may open a WebSocket here: cookies go
    /// along with WebSocket requests from any site, so only this server's
    /// own origin (by the `host` header) and the CORS origins may.
    /// Non-browser clients send no origin and always may.
    pub fn websocket_origin_allowed(&self, origin: Option<&str>, host: Option<&str>) -> bool {
        let Some(origin) = origin else { return true };
        let own = host.is_some_and(|h| origin.split_once("://").is_some_and(|(_, o)| o.eq_ignore_ascii_case(h)));
        let cors = self.http_config().cors.as_ref();
        // `*` is for HTTP only: browsers send cookies with WebSockets
        // whatever CORS says, so any site could subscribe as the user
        own || cors.is_some_and(|c| c.origins.iter().any(|o| o == origin))
    }
}

enum Event {
    Next(String, async_graphql::Response),
    Done(String),
}

struct State<I, F> {
    rumble: Engine,
    incoming: I,
    context: Arc<F>,

    /// The `connection_init` payload, once the client sent it.
    params: Option<Json>,

    ctx: Option<Ctx>,
    ops: SelectAll<BoxStream<'static, Event>>,
    running: HashMap<String, AbortHandle>,
    closed: bool,

    /// Ends the wait for `connection_init`.
    init_timeout: Option<futures_util::future::Shared<futures_util::future::BoxFuture<'static, ()>>>,

    max_message: Option<usize>,
}

fn text(message: Json) -> WsOutput {
    WsOutput::Text(message.to_string())
}

impl Engine {
    /// Serves one WebSocket connection. `incoming` yields the client's text
    /// messages; `context` builds the request context from the payload of
    /// the client's `connection_init` (e.g. a token) and may refuse it.
    /// Query subscriptions call it again before each run, so they follow the
    /// caller's current rights; when it fails, they end. The
    /// returned stream yields what to send, ending when the socket should
    /// close.
    pub fn websocket<I, F, Fut>(&self, incoming: I, context: F) -> BoxStream<'static, WsOutput>
    where
        I: futures_util::Stream<Item = String> + Unpin + Send + 'static,
        F: Fn(Json) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Ctx, Error>> + Send + 'static,
    {
        let state = State {
            rumble: self.clone(),
            incoming,
            context: Arc::new(context),
            params: None,
            ctx: None,
            ops: SelectAll::new(),
            running: HashMap::new(),
            closed: false,
            init_timeout: match (self.inner.limits.connection_init_timeout_ms, &self.inner.sleep) {
                (Some(ms), Some(sleep)) => {
                    Some(futures_util::FutureExt::shared(sleep(std::time::Duration::from_millis(ms))))
                }
                _ => None,
            },
            max_message: self.inner.limits.max_body_bytes,
        };

        stream::unfold(state, |mut s| async move {
            if s.closed {
                return None;
            }

            loop {
                let event = if let (None, Some(timeout)) = (&s.ctx, s.init_timeout.clone()) {
                    match select(s.incoming.next(), timeout).await {
                        Either::Left((m, _)) => Either::Left(m),
                        Either::Right(_) => {
                            s.closed = true;
                            return Some((WsOutput::Close(4408, "Connection initialisation timeout".into()), s));
                        }
                    }
                } else if s.ops.is_empty() {
                    Either::Left(s.incoming.next().await)
                } else {
                    match select(s.incoming.next(), s.ops.next()).await {
                        Either::Left((m, _)) => Either::Left(m),
                        Either::Right((e, _)) => Either::Right(e),
                    }
                };

                let out = match event {
                    Either::Left(None) => {
                        for (_, h) in s.running.drain() {
                            h.abort();
                        }

                        return None;
                    }
                    Either::Left(Some(message)) => s.receive(&message).await,
                    Either::Right(Some(Event::Next(id, response))) => {
                        // a subscription to a missing row goes on: it waits for the row
                        let missing = response.errors.iter().any(|e| {
                            let code = e.extensions.as_ref().and_then(|ext| ext.get("code"));
                            code == Some(&async_graphql::Value::from(crate::ErrorCode::NotFound.name()))
                        });

                        if response.data == async_graphql::Value::Null && response.is_err() && !missing {
                            // never ran: an `error` message ends the operation
                            if let Some(h) = s.running.remove(&id) {
                                h.abort()
                            }

                            Some(text(json!({ "type": "error", "id": id, "payload": response.errors })))
                        } else {
                            Some(text(json!({ "type": "next", "id": id, "payload": response })))
                        }
                    }
                    Either::Right(Some(Event::Done(id))) => {
                        s.running.remove(&id).map(|_| text(json!({ "type": "complete", "id": id })))
                    }
                    Either::Right(None) => None,
                };

                if let Some(out) = out {
                    if matches!(out, WsOutput::Close(..)) {
                        s.closed = true;

                        for (_, h) in s.running.drain() {
                            h.abort();
                        }
                    }

                    return Some((out, s));
                }
            }
        })
        .boxed()
    }
}

impl<I, F, Fut> State<I, F>
where
    F: Fn(Json) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Ctx, Error>> + Send + 'static,
{
    async fn receive(&mut self, message: &str) -> Option<WsOutput> {
        if self.max_message.is_some_and(|max| message.len() > max) {
            return Some(WsOutput::Close(1009, "Message too big".into()));
        }

        let Ok(message) = serde_json::from_str::<Json>(message) else {
            return Some(WsOutput::Close(4400, "Invalid message received".into()));
        };

        let kind = message.get("type").and_then(Json::as_str).unwrap_or("");
        match kind {
            "connection_init" => {
                if self.params.is_some() {
                    return Some(WsOutput::Close(4429, "Too many initialisation requests".into()));
                }

                let payload = message.get("payload").cloned().unwrap_or(Json::Null);
                self.params = Some(payload.clone());

                match (self.context)(payload).await {
                    Ok(ctx) => {
                        self.ctx = Some(ctx);
                        Some(text(json!({ "type": "connection_ack" })))
                    }
                    Err(_) => Some(WsOutput::Close(4403, "Forbidden".into())),
                }
            }
            "ping" => Some(text(json!({ "type": "pong" }))),
            "pong" => None,
            "subscribe" => {
                let Some(ctx) = self.ctx.clone() else {
                    return Some(WsOutput::Close(4401, "Unauthorized".into()));
                };

                let id = message.get("id").and_then(Json::as_str).map(str::to_owned);
                let request = message
                    .get("payload")
                    .cloned()
                    .and_then(|p| serde_json::from_value::<async_graphql::Request>(p).ok());

                let (Some(id), Some(request)) = (id, request) else {
                    return Some(WsOutput::Close(4400, "Invalid message received".into()));
                };

                if self.running.contains_key(&id) {
                    return Some(WsOutput::Close(4409, format!("Subscriber for {id} already exists")));
                }

                let (handle, registration) = AbortHandle::new_pair();
                let (context, params) = (self.context.clone(), self.params.clone().unwrap_or(Json::Null));
                let refresh: crate::session::Refresh = Arc::new(move || Box::pin(context(params.clone())));
                let session = self.rumble.session_refreshing(ctx, "websocket", refresh);
                let responses = self.rumble.execute_stream(session, request);
                let next_id = id.clone();
                let op = Abortable::new(responses, registration).map(move |r| Event::Next(next_id.clone(), r)).chain(
                    stream::once({
                        let id = id.clone();
                        async move { Event::Done(id) }
                    }),
                );

                self.running.insert(id, handle);
                self.ops.push(op.boxed());
                None
            }
            "complete" => {
                if let Some(id) = message.get("id").and_then(Json::as_str)
                    && let Some(h) = self.running.remove(id)
                {
                    h.abort();
                }

                None
            }
            _ => Some(WsOutput::Close(4400, "Invalid message received".into())),
        }
    }
}
