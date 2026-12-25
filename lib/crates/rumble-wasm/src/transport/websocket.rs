//! GraphQL over WebSockets, with [crossws](https://crossws.h3.dev) in TypeScript.

use futures_channel::mpsc::{UnboundedSender, unbounded};
use futures_util::StreamExt;
use futures_util::future::{AbortHandle, Abortable};
use js_sys::Function;
use rumble_core::WsOutput;
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;
use web_sys::Url;

use super::context_from;
use crate::engine::Engine;
use crate::runtime;

#[wasm_bindgen(typescript_custom_section)]
const TYPES: &str = r#"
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
    #[wasm_bindgen(typescript_type = "WebSocketPeer")]
    pub type WebSocketPeer;

    #[wasm_bindgen(method, getter)]
    fn request(this: &WebSocketPeer) -> Option<web_sys::Request>;

    #[wasm_bindgen(method, catch)]
    fn send(this: &WebSocketPeer, data: &str) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn close(this: &WebSocketPeer, code: u16, reason: &str) -> Result<(), JsValue>;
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

        if !self.inner.websocket_origin_allowed(origin.as_deref(), host.as_deref()) {
            // it would act with this browser's cookies
            peer.close(4403, "Forbidden")?;
            return Ok(None);
        }

        let (tx, rx) = unbounded::<String>();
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
                    WsOutput::Text(text) => peer.send(&text).map(drop),
                    WsOutput::Close(code, reason) => peer.close(code, &reason),
                };
            }
        });

        Ok(Some(WsConnection { tx, abort }))
    }
}

/// One WebSocket connection.
#[wasm_bindgen]
pub struct WsConnection {
    tx: UnboundedSender<String>,
    abort: AbortHandle,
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

impl Drop for WsConnection {
    fn drop(&mut self) {
        self.close();
    }
}
