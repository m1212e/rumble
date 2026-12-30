//! GraphQL over WebSockets, with [crossws](https://crossws.h3.dev) in TypeScript.

use std::cell::Cell;
use std::rc::Rc;

use futures_channel::mpsc::{UnboundedSender, unbounded};
use futures_util::future::{AbortHandle, Abortable};
use futures_util::{FutureExt, StreamExt};
use js_sys::{Function, Promise};
use rumble::engine::WsOutput;
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;
use web_sys::Url;

use super::context_from;
use crate::engine::Engine;
use crate::{js, runtime};

#[wasm_bindgen(typescript_custom_section)]
const TYPES: &str = r#"
/**
 * What we use of a crossws `Peer`, so crossws stays optional.
 */
export type WebSocketPeer = {
    request?: Request;
    send(data: string): unknown;
    close(code?: number, reason?: string): void;
    bufferedAmount?: number;
    waitForDrain?(options: {
        threshold: number;
        pollInterval: number;
    }): Promise<void>;
};
"#;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "WebSocketPeer")]
    #[derive(Clone)]
    pub type WebSocketPeer;

    #[wasm_bindgen(method, getter)]
    fn request(this: &WebSocketPeer) -> Option<web_sys::Request>;

    #[wasm_bindgen(method, catch)]
    fn send(this: &WebSocketPeer, data: &str) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn close(this: &WebSocketPeer, code: u16, reason: &str) -> Result<(), JsValue>;

    #[wasm_bindgen(method, getter, js_name = bufferedAmount)]
    fn buffered_amount(this: &WebSocketPeer) -> Option<f64>;

    #[wasm_bindgen(method, catch, js_name = waitForDrain)]
    fn wait_for_drain(this: &WebSocketPeer, options: &JsValue) -> Result<Promise, JsValue>;
}

/// Bytes that may wait for a client to read them before the next result does.
/// Bun drops messages beyond 16 MiB, Node keeps them all in memory.
const MAX_BUFFERED: f64 = 1024.0 * 1024.0;

/// Bytes of messages that may wait for the engine, which reads none while it
/// waits for the client.
const MAX_WAITING: usize = 16 * 1024 * 1024;

/// Waits for a client that reads slower than results come. Servers whose
/// sockets don't tell what they hold back are not waited for.
async fn drained(peer: &WebSocketPeer) {
    if peer.buffered_amount().is_none_or(|bytes| bytes <= MAX_BUFFERED) || js::method(peer, "waitForDrain").is_none() {
        return;
    }

    let options = js::object(&[("threshold", (MAX_BUFFERED / 4.0).into()), ("pollInterval", 20.into())]);
    if let Ok(drained) = peer.wait_for_drain(&options) {
        let _ = runtime::await_js(drained).await;
    }
}

#[wasm_bindgen]
impl Engine {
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
                let host = header("host").or_else(|| Url::new(&request.url()).ok().map(|url| url.host()));
                (header("origin"), host)
            }
            None => (None, None),
        };

        if !self.engine.websocket_origin_allowed(origin.as_deref(), host.as_deref()) {
            // it would act with this browser's cookies
            peer.close(4403, "Forbidden")?;
            return Ok(None);
        }

        let (tx, rx) = unbounded::<String>();
        let waiting = Rc::new(Cell::new(0));
        let rx = SendWrapper::new(rx.inspect({
            let waiting = waiting.clone();
            move |message| waiting.set(waiting.get() - message.len())
        }));

        let context = SendWrapper::new(context);
        let out = self.engine.websocket(rx, move |payload| {
            let payload = js_sys::JSON::parse(&payload.to_string()).unwrap_or(JsValue::NULL);
            SendWrapper::new(context_from(context.call1(&JsValue::NULL, &payload)))
        });

        let (abort, registration) = AbortHandle::new_pair();
        let mut out = out;
        let socket = peer.clone();
        let sending = async move {
            while let Some(message) = out.next().await {
                let _ = match message {
                    WsOutput::Text(text) => peer.send(&text).map(drop),
                    WsOutput::Close(code, reason) => peer.close(code, &reason),
                };

                drained(&peer).await;
            }
        };

        runtime::spawn_detached(Abortable::new(sending, registration).map(drop));
        Ok(Some(WsConnection { tx, abort, waiting, socket }))
    }
}

/// One WebSocket connection.
#[wasm_bindgen]
pub struct WsConnection {
    tx: UnboundedSender<String>,
    abort: AbortHandle,

    /// Bytes of messages the engine has not read yet.
    waiting: Rc<Cell<usize>>,

    socket: WebSocketPeer,
}

#[wasm_bindgen]
impl WsConnection {
    /// A text message from the client.
    pub fn receive(&self, message: String) {
        if self.abort.is_aborted() {
            return;
        }

        let waiting = self.waiting.get() + message.len();
        if waiting > MAX_WAITING {
            let _ = self.socket.close(1013, "Too many messages");
            return self.close();
        }

        self.waiting.set(waiting);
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

impl Drop for WsConnection {
    fn drop(&mut self) {
        self.close();
    }
}
