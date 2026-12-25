//! How requests reach the engine: in process, over HTTP (GraphQL, REST, MCP and
//! server-sent events) and over WebSockets.

use std::collections::VecDeque;

use futures_util::future::{AbortHandle, Abortable};
use futures_util::stream::BoxStream;
use wasm_bindgen_futures::JsFuture;

use super::*;

#[wasm_bindgen(typescript_custom_section)]
const TYPES: &str = r#"
/**
 * A GraphQL operation to run, as sent over HTTP.
 */
export type GraphQLRequest = {
    query: string;
    variables?: Record<string, unknown> | null;
    operationName?: string | null;
};

/**
 * The result of a GraphQL operation.
 */
export type GraphQLResponse = {
    data?: any;
    errors?: {
        message: string;
        path?: (string | number)[];
        locations?: unknown;

        /**
         * Holds the error `code`; check it to tell kinds of errors apart.
         */
        extensions?: Record<string, unknown>;
    }[];
};

/**
 * What we use of a crossws `Peer`, so crossws stays optional.
 */
export type WebSocketPeer = {
    request?: Request;
    send(data: string): unknown;
    close(code?: number, reason?: string): void;
};
"#;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "GraphQLRequest")]
    pub type GraphQLRequest;

    #[wasm_bindgen(method, getter)]
    fn query(this: &GraphQLRequest) -> JsValue;

    #[wasm_bindgen(method, getter)]
    fn variables(this: &GraphQLRequest) -> JsValue;

    #[wasm_bindgen(method, getter, js_name = operationName)]
    fn operation_name(this: &GraphQLRequest) -> Option<String>;

    #[wasm_bindgen(typescript_type = "WebSocketPeer")]
    pub type WebSocketPeer;

    #[wasm_bindgen(method, getter)]
    fn request(this: &WebSocketPeer) -> Option<web_sys::Request>;

    #[wasm_bindgen(method, catch)]
    fn send(this: &WebSocketPeer, data: &str) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn close(this: &WebSocketPeer, code: u16, reason: &str) -> Result<(), JsValue>;
}

impl GraphQLRequest {
    fn read(&self) -> Result<async_graphql::Request, JsValue> {
        let query = self.query().as_string().ok_or_else(|| err("`query` must be a string"))?;
        let mut request = async_graphql::Request::new(query);

        let variables = self.variables();
        if variables.is_truthy() {
            request = request.variables(async_graphql::Variables::from_json(js_to_json(&variables)?));
        }

        if let Some(name) = self.operation_name() {
            request = request.operation_name(name);
        }

        Ok(request)
    }
}

/// The request context the `context` option built, which may be a promise.
async fn context_from(built: Result<JsValue, JsValue>) -> Result<rumble::Ctx, rumble::Error> {
    let value = match built.map_err(js_error)?.dyn_into::<Promise>() {
        Ok(promise) => runtime::await_js(promise).await.map_err(js_error)?,
        Err(value) => value,
    };

    Ok(Arc::new(SendWrapper::new(value)))
}

#[wasm_bindgen]
impl Engine {
    /// Executes a GraphQL request for the caller `context` describes.
    #[wasm_bindgen(unchecked_return_type = "Promise<GraphQLResponse>")]
    pub fn execute(&self, request: &GraphQLRequest, context: JsValue) -> Result<Promise, JsValue> {
        let request = request.read()?;
        let engine = self.inner.clone();
        let session = engine.session(Arc::new(SendWrapper::new(context)));

        Ok(runtime::spawn(async move {
            let response = engine.execute(session, request).await;
            js_sys::JSON::parse(&serde_json::to_string(&response).map_err(err)?)
        }))
    }

    /// Executes a request that may be a subscription.
    pub fn subscribe(&self, request: &GraphQLRequest, context: JsValue) -> Result<Subscription, JsValue> {
        let session = self.inner.session(Arc::new(SendWrapper::new(context)));
        Ok(Subscription::new(self.inner.execute_stream(session, request.read()?).boxed()))
    }

    /// Answers a request over HTTP. `context(mcp)` builds the request context,
    /// `mcp` tells whether the request came in over MCP.
    #[wasm_bindgen(unchecked_return_type = "Promise<Response>")]
    pub fn handle(
        &self,
        request: web_sys::Request,
        #[wasm_bindgen(unchecked_param_type = "(mcp: boolean) => unknown")] context: Function,
    ) -> Promise {
        let engine = self.inner.clone();

        // the client may send slowly: the runtime starts once the body is
        // here, as it would busy-wait for it
        wasm_bindgen_futures::future_to_promise(async move {
            let read = http_request(&request, engine.limits().max_body_bytes).await?;
            let mcp = engine.http_config().mcp.as_ref().is_some_and(|m| rumble::mcp::is_mcp_path(m, &read.url));
            let context = Arc::new(SendWrapper::new(context));

            let answer = runtime::spawn(async move {
                let response = engine.handle(read, move |_| {
                    let built = context.call1(&JsValue::NULL, &mcp.into());
                    SendWrapper::new(context_from(built))
                });

                http_response(response.await, &request).map(Into::into)
            });

            JsFuture::from(answer).await
        })
    }

    /// Serves a WebSocket (protocol `graphql-transport-ws`), unless another
    /// site's page opened it. `context(params)` builds the request context from
    /// the client's `connection_init` payload and may throw to refuse it.
    pub fn connect(
        &self,
        peer: WebSocketPeer,
        #[wasm_bindgen(unchecked_param_type = "(params: Record<string, unknown> | null) => unknown")] context: Function,
    ) -> Result<Option<WsConnection>, JsValue> {
        let (origin, host) = match peer.request() {
            Some(request) => {
                let header = |name| request.headers().get(name).ok().flatten();
                let host = header("host").or_else(|| web_sys::Url::new(&request.url()).ok().map(|url| url.host()));
                (header("origin"), host)
            }
            None => (None, None),
        };

        if !self.inner.websocket_origin_allowed(origin.as_deref(), host.as_deref()) {
            // it would act with this browser's cookies
            peer.close(4403, "Forbidden")?;
            return Ok(None);
        }

        let (tx, rx) = futures_channel::mpsc::unbounded::<String>();
        let context = SendWrapper::new(context);
        let out = self.inner.websocket(rx, move |payload| {
            let payload = js_sys::JSON::parse(&payload.to_string()).unwrap_or(JsValue::NULL);
            SendWrapper::new(context_from(context.call1(&JsValue::NULL, &payload)))
        });

        let (abort, registration) = AbortHandle::new_pair();
        let mut out = Abortable::new(out, registration);
        runtime::spawn_detached(async move {
            while let Some(message) = out.next().await {
                let _ = match message {
                    rumble::WsOutput::Text(text) => peer.send(&text).map(drop),
                    rumble::WsOutput::Close(code, reason) => peer.close(code, &reason),
                };
            }
        });

        Ok(Some(WsConnection { tx, abort }))
    }
}

/// Reads a fetch `Request`. Of a body larger than `max` it reads only enough
/// for the engine to refuse it, so a huge upload doesn't fill the memory.
async fn http_request(request: &web_sys::Request, max: Option<usize>) -> Result<rumble::HttpRequest, JsValue> {
    let headers = Array::from(&request.headers())
        .iter()
        .map(|pair| {
            let pair: Array = pair.unchecked_into();
            (pair.get(0).as_string().unwrap_or_default(), pair.get(1).as_string().unwrap_or_default())
        })
        .collect();

    let mut out = rumble::HttpRequest { method: request.method(), url: request.url(), headers, body: vec![] };

    let max = max.unwrap_or(usize::MAX);
    let declared = out.header("content-length").and_then(|l| l.trim().parse::<usize>().ok());
    if matches!(out.method.as_str(), "GET" | "HEAD") || declared.is_some_and(|l| l > max) {
        return Ok(out);
    }

    if let Some(stream) = request.body() {
        let reader: web_sys::ReadableStreamDefaultReader = stream.get_reader().unchecked_into();

        loop {
            let chunk = JsFuture::from(reader.read()).await?;
            if Reflect::get(&chunk, &"done".into())?.is_truthy() {
                break;
            }

            let chunk: js_sys::Uint8Array = Reflect::get(&chunk, &"value".into())?.dyn_into()?;
            out.body.extend(chunk.to_vec());

            if out.body.len() > max {
                let _ = JsFuture::from(reader.cancel()).await;
                break;
            }
        }
    }

    // some clients send a byte order mark, which JSON doesn't allow
    if out.body.starts_with(b"\xEF\xBB\xBF") {
        out.body.drain(..3);
    }

    Ok(out)
}

/// Builds the fetch `Response` to `request`.
fn http_response(response: rumble::HttpResponse, request: &web_sys::Request) -> Result<web_sys::Response, JsValue> {
    let headers: Array = response.headers.into_iter().map(|(k, v)| Array::of2(&k.into(), &v.into())).collect();
    let init = web_sys::ResponseInit::new();
    init.set_status(response.status);
    init.set_headers(&headers);

    match response.body {
        // may not have a body, not even an empty one
        _ if response.status == 204 => web_sys::Response::new_with_opt_str_and_init(None, &init),
        rumble::Body::Bytes(bytes) => {
            let bytes = js_sys::Uint8Array::from(&bytes[..]);
            web_sys::Response::new_with_opt_js_u8_array_and_init(Some(&bytes), &init)
        }
        rumble::Body::Stream(events) => {
            let events = event_stream(events, request)?;
            web_sys::Response::new_with_opt_readable_stream_and_init(Some(&events), &init)
        }
    }
}

/// Server-sent events as the body of a response, until the client goes away.
fn event_stream(
    events: BoxStream<'static, Vec<u8>>,
    request: &web_sys::Request,
) -> Result<web_sys::ReadableStream, JsValue> {
    let (abort, registration) = AbortHandle::new_pair();
    let stop = Closure::<dyn Fn()>::new(move || {
        abort.abort();
        runtime::pump();
    })
    .into_js_value();

    // hand-made requests may come without a signal
    let signal = Reflect::get(request, &"signal".into())?;
    if signal.is_truthy() {
        let signal: web_sys::AbortSignal = signal.unchecked_into();
        if signal.aborted() {
            // the client left while the answer was being made
            stop.unchecked_ref::<Function>().call0(&JsValue::NULL)?;
        } else {
            signal.add_event_listener_with_callback("abort", stop.unchecked_ref())?;
        }
    }

    let controller = Rc::new(OnceCell::new());
    let started = controller.clone();
    let start = Closure::once_into_js(move |c: web_sys::ReadableStreamDefaultController| {
        let _ = started.set(c);
    });

    let source = js_sys::Object::new();
    Reflect::set(&source, &"start".into(), &start)?;
    Reflect::set(&source, &"cancel".into(), &stop)?;
    let stream = web_sys::ReadableStream::new_with_underlying_source(&source)?;
    let controller = controller.get().cloned().ok_or_else(|| err("the response stream did not start"))?;

    let mut events = Abortable::new(events, registration);
    runtime::spawn_detached(async move {
        while let Some(chunk) = events.next().await {
            let _ = controller.enqueue_with_chunk(&js_sys::Uint8Array::from(&chunk[..]));
        }

        // fails when the client cancelled, which closed it already
        let _ = controller.close();
    });

    Ok(stream)
}

/// The responses of a running subscription that nobody read yet, or the reads
/// that wait for one.
#[derive(Default)]
struct Inbox {
    responses: VecDeque<async_graphql::Response>,
    reads: VecDeque<Function>,
    ended: bool,
}

impl Inbox {
    fn end(inbox: &RefCell<Self>) {
        inbox.borrow_mut().ended = true;
        let reads = std::mem::take(&mut inbox.borrow_mut().reads);
        for resolve in reads {
            let _ = resolve.call0(&JsValue::NULL);
        }
    }
}

fn response_to_js(response: &async_graphql::Response) -> Result<JsValue, JsValue> {
    js_sys::JSON::parse(&serde_json::to_string(response).map_err(err)?)
}

/// A running subscription. It stops when JS lets go of it (garbage collected),
/// so what feeds the inbox must not hold it.
#[wasm_bindgen]
pub struct Subscription {
    inbox: Rc<RefCell<Inbox>>,
    abort: AbortHandle,
}

impl Subscription {
    fn new(responses: BoxStream<'static, async_graphql::Response>) -> Self {
        let inbox = Rc::new(RefCell::new(Inbox::default()));
        let (abort, registration) = AbortHandle::new_pair();
        let mut responses = Abortable::new(responses, registration);

        let filled = inbox.clone();
        runtime::spawn_detached(async move {
            while let Some(response) = responses.next().await {
                let read = filled.borrow_mut().reads.pop_front();
                match read {
                    Some(resolve) => {
                        let value = response_to_js(&response).unwrap_or_else(|e| e);
                        let _ = resolve.call1(&JsValue::NULL, &value);
                    }
                    None => filled.borrow_mut().responses.push_back(response),
                }
            }

            Inbox::end(&filled);
        });

        Self { inbox, abort }
    }
}

#[wasm_bindgen]
impl Subscription {
    /// The next response; `undefined` once the subscription ended.
    #[wasm_bindgen(unchecked_return_type = "Promise<GraphQLResponse | undefined>")]
    pub fn next(&self) -> Result<Promise, JsValue> {
        let mut inbox = self.inbox.borrow_mut();
        if let Some(response) = inbox.responses.pop_front() {
            return Ok(Promise::resolve(&response_to_js(&response)?));
        }

        if inbox.ended {
            return Ok(Promise::resolve(&JsValue::UNDEFINED));
        }

        Ok(Promise::new(&mut |resolve, _| inbox.reads.push_back(resolve)))
    }

    /// Stops the subscription and drops what was not read.
    pub fn close(&self) {
        self.inbox.borrow_mut().responses.clear();
        Inbox::end(&self.inbox);
        self.abort.abort();
        runtime::pump();
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.close();
    }
}

impl Drop for WsConnection {
    fn drop(&mut self) {
        self.tx.close_channel();
        self.abort.abort();
        runtime::pump();
    }
}

/// One WebSocket connection.
#[wasm_bindgen]
pub struct WsConnection {
    tx: futures_channel::mpsc::UnboundedSender<String>,
    abort: futures_util::future::AbortHandle,
}

#[wasm_bindgen]
impl WsConnection {
    /// A text message from the client.
    pub fn receive(&self, message: String) {
        let _ = self.tx.unbounded_send(message);
        runtime::pump();
    }

    /// The socket closed.
    pub fn close(&self) {
        self.tx.close_channel();
        self.abort.abort();
        runtime::pump();
    }
}
