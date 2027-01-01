//! GraphQL over WebSocket with the `graphql-transport-ws` protocol (the one
//! of the `graphql-ws` client), independent of any server framework and
//! runtime: hosts feed the text messages they receive into
//! [`Engine::websocket`] and send out what it yields. async-graphql's own
//! `WebSocket` reads the system clock, which panics in wasm, and has no timeout
//! for the init message and no limit of operations.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::Arc;

use async_graphql::{Request, Response, ServerError};
use futures_util::future::{pending, select};
use futures_util::stream::{self, AbortHandle, Abortable, BoxStream, SelectAll};
use futures_util::{FutureExt, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::engine::error::INTERNAL_SERVER_ERROR;
use crate::engine::http::never_ran;
use crate::engine::instance::failure;
use crate::engine::session::{Refresh, Transport};
use crate::engine::{BoxFuture, Ctx, Engine, Error};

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

const TOO_BIG: u16 = 1009;
const TRY_AGAIN: u16 = 1013;
const INVALID_MESSAGE: u16 = 4400;
const UNAUTHORIZED: u16 = 4401;
const FORBIDDEN: u16 = 4403;
const INIT_TIMEOUT: u16 = 4408;
const DUPLICATE_ID: u16 = 4409;
const REPEATED_INIT: u16 = 4429;

/// What clients send.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    ConnectionInit {
        #[serde(default)]
        payload: Json,
    },
    Ping,
    Pong,
    Subscribe {
        id: String,
        payload: Box<Request>,
    },
    Complete {
        id: String,
    },
}

/// What clients get.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMessage<'a> {
    ConnectionAck,
    Pong,
    Next { id: &'a str, payload: &'a Response },
    Error { id: &'a str, payload: &'a [ServerError] },
    Complete { id: &'a str },
}

/// What a connection waits for.
enum Event {
    Message(String),

    /// The client closed the socket.
    Gone,

    /// The client sent no `connection_init` in time.
    InitTimeout,

    Result(String, Response),
    Done(String),
}

/// The engine an operation runs on, for an instance with several.
pub(crate) type Choose = Arc<dyn Fn(&Request) -> BoxFuture<Result<Engine, Error>> + Send + Sync>;

struct Connection<I, F> {
    engine: Engine,

    /// Without it, every operation runs on `engine`.
    choose: Option<Choose>,

    incoming: I,

    /// The host's function that makes a context of the init payload.
    context: Arc<F>,

    /// The `connection_init` payload, once the client sent it.
    params: Option<Json>,

    /// The context of the caller, once `context` let them in.
    ctx: Option<Ctx>,

    operations: SelectAll<BoxStream<'static, Event>>,

    /// The running operations by the client's ids.
    running: HashMap<String, AbortHandle>,

    closed: bool,

    /// Ends the wait for `connection_init`.
    init_timeout: Option<BoxFuture<()>>,
}

/// The answer when there is no engine for an operation.
pub(crate) fn never_chosen(e: &Error) -> Response {
    match e.code() {
        Some(code) => failure(e.message(), code.name()),
        None => {
            tracing::error!(error = %e, "the API for this request could not be built");
            failure("Unexpected error.", INTERNAL_SERVER_ERROR)
        }
    }
}

fn text(message: ServerMessage<'_>) -> WsOutput {
    WsOutput::Text(serde_json::to_string(&message).expect("messages are plain JSON"))
}

fn close(code: u16, reason: impl Into<String>) -> WsOutput {
    WsOutput::Close(code, reason.into())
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
        I: Stream<Item = String> + Unpin + Send + 'static,
        F: Fn(Json) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Ctx, Error>> + Send + 'static,
    {
        self.websocket_choosing(incoming, context, None)
    }

    /// [`websocket`](Self::websocket) whose operations may run on other engines.
    pub(crate) fn websocket_choosing<I, F, Fut>(
        &self,
        incoming: I,
        context: F,
        choose: Option<Choose>,
    ) -> BoxStream<'static, WsOutput>
    where
        I: Stream<Item = String> + Unpin + Send + 'static,
        F: Fn(Json) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Ctx, Error>> + Send + 'static,
    {
        let connection = Connection {
            engine: self.clone(),
            choose,
            incoming,
            context: Arc::new(context),
            params: None,
            ctx: None,
            operations: SelectAll::new(),
            running: HashMap::new(),
            closed: false,
            init_timeout: self.shared.limits.connection_init_timeout.map(|t| self.shared.runtime.sleep(t)),
        };

        stream::unfold(connection, |mut connection| async move { Some((connection.next().await?, connection)) }).boxed()
    }
}

impl<I, F, Fut> Connection<I, F>
where
    I: Stream<Item = String> + Unpin,
    F: Fn(Json) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Ctx, Error>> + Send + 'static,
{
    /// The next thing to send; `None` when the connection ends.
    async fn next(&mut self) -> Option<WsOutput> {
        while !self.closed {
            let output = match self.event().await {
                Event::Gone => return None,
                Event::InitTimeout => Some(close(INIT_TIMEOUT, "Connection initialisation timeout")),
                Event::Message(message) => self.receive(&message).await,
                Event::Result(id, response) => Some(self.result(id, &response)),
                Event::Done(id) => {
                    self.running.remove(&id);
                    Some(text(ServerMessage::Complete { id: &id }))
                }
            };

            if let Some(output) = output {
                if matches!(output, WsOutput::Close(..)) {
                    self.closed = true;
                    self.operations.clear();
                }

                return Some(output);
            }
        }

        None
    }

    async fn event(&mut self) -> Event {
        let message = self.incoming.next().map(|message| message.map_or(Event::Gone, Event::Message));
        if self.ctx.is_none()
            && let Some(timeout) = &mut self.init_timeout
        {
            return select(message, timeout.map(|()| Event::InitTimeout)).await.factor_first().0;
        }

        let operations = &mut self.operations;
        let operation = async move {
            match operations.next().await {
                Some(event) => event,
                // nothing runs: only a message can come
                None => pending().await,
            }
        };

        select(message, pin!(operation)).await.factor_first().0
    }

    async fn receive(&mut self, message: &str) -> Option<WsOutput> {
        if self.engine.shared.limits.max_body_bytes.is_some_and(|max| message.len() > max) {
            return Some(close(TOO_BIG, "Message too big"));
        }

        match serde_json::from_str(message) {
            Ok(ClientMessage::ConnectionInit { payload }) => Some(self.init(payload).await),
            Ok(ClientMessage::Ping) => Some(text(ServerMessage::Pong)),
            Ok(ClientMessage::Pong) => None,
            Ok(ClientMessage::Subscribe { id, payload }) => self.subscribe(id, *payload),
            Ok(ClientMessage::Complete { id }) => {
                if let Some(operation) = self.running.remove(&id) {
                    operation.abort();
                }

                None
            }
            Err(_) => Some(close(INVALID_MESSAGE, "Invalid message received")),
        }
    }

    async fn init(&mut self, params: Json) -> WsOutput {
        if self.params.is_some() {
            return close(REPEATED_INIT, "Too many initialisation requests");
        }

        self.params = Some(params.clone());

        match (self.context)(params).await {
            Ok(ctx) => {
                self.ctx = Some(ctx);
                text(ServerMessage::ConnectionAck)
            }
            Err(e) => match self.engine.context_failure(&e) {
                // the server's fault, not the client's
                (500.., _) => close(TRY_AGAIN, "Try again later"),
                _ => close(FORBIDDEN, "Forbidden"),
            },
        }
    }

    /// Starts an operation; an answer only when it can't.
    fn subscribe(&mut self, id: String, request: Request) -> Option<WsOutput> {
        let Some(ctx) = self.ctx.clone() else {
            return Some(close(UNAUTHORIZED, "Unauthorized"));
        };

        if self.running.contains_key(&id) {
            return Some(close(DUPLICATE_ID, format!("Subscriber for {id} already exists")));
        }

        let most = self.engine.shared.limits.max_connection_operations;
        if let Some(most) = most.filter(|most| self.running.len() >= *most) {
            let message = format!("a connection runs at most {most} operations at once");
            return Some(text(ServerMessage::Error { id: &id, payload: &[ServerError::new(message, None)] }));
        }

        let (context, params) = (self.context.clone(), self.params.clone().unwrap_or(Json::Null));
        let refresh: Refresh = Arc::new(move || Box::pin(context(params.clone())));
        let run = move |engine: Engine, request| {
            engine.execute_stream(engine.session_refreshing(ctx, Transport::WebSocket, refresh), request)
        };

        let results = match &self.choose {
            None => run(self.engine.clone(), request),
            Some(choose) => {
                let engine = choose(&request);
                let results = async move {
                    match engine.await {
                        Ok(engine) => run(engine, request),
                        Err(e) => stream::once(std::future::ready(never_chosen(&e))).boxed(),
                    }
                };

                stream::once(results).flatten().boxed()
            }
        };

        let (result_id, done) = (id.clone(), Event::Done(id.clone()));
        let events =
            results.map(move |response| Event::Result(result_id.clone(), response)).chain(stream::once(async { done }));

        // stopped, it says nothing more, not even that it is done: the client
        // may use the id again already
        let (handle, registration) = AbortHandle::new_pair();
        self.running.insert(id, handle);
        self.operations.push(Abortable::new(events, registration).boxed());
        None
    }

    /// The message for a result. An operation that never ran ends with an
    /// `error`; errors of one that runs are part of its results.
    fn result(&mut self, id: String, response: &Response) -> WsOutput {
        if !never_ran(response) {
            return text(ServerMessage::Next { id: &id, payload: response });
        }

        if let Some(operation) = self.running.remove(&id) {
            operation.abort();
        }

        text(ServerMessage::Error { id: &id, payload: &response.errors })
    }
}
