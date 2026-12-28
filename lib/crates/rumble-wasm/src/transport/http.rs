//! GraphQL, REST, MCP and server-sent events over HTTP, as the fetch API has it.

use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::future::{AbortHandle, Abortable};
use futures_util::stream::BoxStream;
use js_sys::{Array, Function, Promise, Uint8Array};
use rumble_core::{Body, HttpRequest, HttpResponse};
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, future_to_promise};
use web_sys::{
    AbortSignal, ReadableStream, ReadableStreamDefaultController, ReadableStreamDefaultReader, Request, Response,
    ResponseInit,
};

use super::context_from;
use crate::engine::Engine;
use crate::errors::err;
use crate::scope::Scope;
use crate::{js, runtime};

#[wasm_bindgen]
impl Engine {
    /// Answers a request over HTTP. `context(mcp)` builds the request context,
    /// `mcp` tells whether the request came in over MCP.
    #[wasm_bindgen(unchecked_return_type = "Promise<Response>")]
    pub fn handle(
        &self,
        request: Request,
        #[wasm_bindgen(unchecked_param_type = "(mcp: boolean) => unknown")] context: Function,
    ) -> Promise {
        let engine = self.inner.clone();

        // the runtime starts once the body is here
        let answer = Scope::current().hold(async move {
            let read = http_request(&request, engine.limits().max_body_bytes).await?;
            let is_mcp = engine.http_config().mcp.as_ref().is_some_and(|m| m.at(&read.url));
            let context = Arc::new(SendWrapper::new(context));

            let answer = runtime::spawn(async move {
                let response = engine.handle(read, move |_| {
                    let built = context.call1(&JsValue::NULL, &is_mcp.into());
                    SendWrapper::new(context_from(built))
                });

                http_response(response.await, &request).map(Into::into)
            });

            JsFuture::from(answer).await
        });

        future_to_promise(answer)
    }
}

/// Reads a fetch `Request`. Of a body larger than `max` it reads only enough
/// for the engine to refuse it, so a huge upload doesn't fill the memory.
async fn http_request(request: &Request, max: Option<usize>) -> Result<HttpRequest, JsValue> {
    let headers = Array::from(&request.headers())
        .iter()
        .map(|pair| {
            let pair: Array = pair.unchecked_into();
            (pair.get(0).as_string().unwrap_or_default(), pair.get(1).as_string().unwrap_or_default())
        })
        .collect();

    let mut out = HttpRequest { method: request.method(), url: request.url(), headers, body: vec![] };

    let max = max.unwrap_or(usize::MAX);
    let declared = out.header("content-length").and_then(|l| l.trim().parse::<usize>().ok());
    if matches!(out.method.as_str(), "GET" | "HEAD") || declared.is_some_and(|l| l > max) {
        return Ok(out);
    }

    if let Some(stream) = request.body() {
        // `getReader` throws then
        if request.body_used() || stream.locked() {
            return Err(err("rumble: the body of the request was already read, pass a `request.clone()`"));
        }

        let reader: ReadableStreamDefaultReader = stream.get_reader().unchecked_into();

        loop {
            let chunk = JsFuture::from(reader.read()).await?;
            if js::get(&chunk, "done")?.is_truthy() {
                break;
            }

            let chunk: Uint8Array = js::get(&chunk, "value")?.dyn_into()?;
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
fn http_response(response: HttpResponse, request: &Request) -> Result<Response, JsValue> {
    let headers: Array = response.headers.into_iter().map(|(k, v)| Array::of2(&k.into(), &v.into())).collect();
    let init = ResponseInit::new();
    init.set_status(response.status);
    init.set_headers(&headers);

    match response.body {
        // may not have a body, not even an empty one
        _ if response.status == 204 => Response::new_with_opt_str_and_init(None, &init),
        Body::Bytes(bytes) => {
            let bytes = Uint8Array::from(&bytes[..]);
            Response::new_with_opt_js_u8_array_and_init(Some(&bytes), &init)
        }
        Body::Stream(events) => {
            let events = event_stream(events, request)?;
            Response::new_with_opt_readable_stream_and_init(Some(&events), &init)
        }
    }
}

/// Server-sent events as the body of a response, until the client goes away.
fn event_stream(events: BoxStream<'static, Vec<u8>>, request: &Request) -> Result<ReadableStream, JsValue> {
    let (abort, registration) = AbortHandle::new_pair();
    let stop = Closure::<dyn Fn()>::new(move || {
        abort.abort();
        runtime::pump();
    })
    .into_js_value();

    // hand-made requests may come without a signal
    let signal = js::get(request, "signal")?;
    if signal.is_truthy() {
        let signal: AbortSignal = signal.unchecked_into();
        if signal.aborted() {
            // the client left while the answer was being made
            stop.unchecked_ref::<Function>().call0(&JsValue::NULL)?;
        } else {
            signal.add_event_listener_with_callback("abort", stop.unchecked_ref())?;
        }
    }

    let controller = Rc::new(OnceCell::new());
    let started = controller.clone();
    let start = Closure::once_into_js(move |c: ReadableStreamDefaultController| {
        let _ = started.set(c);
    });

    let source = js::object(&[("start", start), ("cancel", stop)]);
    let stream = ReadableStream::new_with_underlying_source(&source)?;
    let controller = controller.get().cloned().ok_or_else(|| err("the response stream did not start"))?;

    let mut events = Abortable::new(events, registration);
    runtime::spawn_detached(async move {
        while let Some(chunk) = events.next().await {
            let _ = controller.enqueue_with_chunk(&Uint8Array::from(&chunk[..]));
        }

        // fails when the client cancelled, which closed it already
        let _ = controller.close();
    });

    Ok(stream)
}
