//! What the engine uses of the JS runtime around it: globals every host has.

use std::time::Duration;

use js_sys::{Function, Promise};
use rumble_core::{BoxFuture, Error};
use wasm_bindgen::prelude::*;
use web_sys::{AbortSignal, Headers, RequestInit, RequestRedirect, Response};

use crate::call::boxed;
use crate::errors::js_error;
use crate::runtime;

#[wasm_bindgen]
extern "C" {
    /// Milliseconds since some fixed time.
    #[wasm_bindgen(js_namespace = performance)]
    pub fn now() -> f64;

    /// The text JS prints for a value, e.g. `Error: no broker`.
    #[wasm_bindgen(catch, js_name = String)]
    pub fn js_text(value: &JsValue) -> Result<String, JsValue>;

    #[wasm_bindgen(js_name = setTimeout)]
    fn set_timeout(f: &Function, ms: f64) -> Timer;

    #[wasm_bindgen(js_name = clearTimeout)]
    fn clear_timeout(timer: &Timer);

    /// A number in browsers and workers, an object in Node.
    type Timer;

    #[wasm_bindgen(method, catch)]
    fn unref(this: &Timer) -> Result<(), JsValue>;

    #[wasm_bindgen(catch)]
    fn fetch(url: &str, init: &RequestInit) -> Result<Promise, JsValue>;
}

/// Stops its timer when nobody waits for it any more.
struct Running(Option<Timer>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.iter().for_each(clear_timeout);
    }
}

/// The timer for query timeouts, subscription lifetimes, debouncing and keep-alives. It
/// doesn't keep the process alive.
pub fn sleep(d: Duration) -> BoxFuture<()> {
    boxed(async move {
        // longer than setTimeout's limit would fire at once
        let ms = d.as_millis().min(i32::MAX as u128) as f64;
        let mut timer = Running(None);
        let promise = Promise::new(&mut |resolve, _| {
            let started = set_timeout(&resolve, ms);
            // only Node, Bun and Deno have `unref`
            let _ = started.unref();
            timer.0 = Some(started);
        });

        let _ = runtime::await_js(promise).await;
    })
}

/// How long the target of a webhook may take to answer, in milliseconds.
const DELIVERY_TIMEOUT: u32 = 30_000;

/// POSTs `body` as JSON; fails unless the answer is a 2xx. A redirect is none:
/// whoever gave the address could send the server elsewhere with it.
pub async fn post_json(url: String, body: serde_json::Value) -> Result<(), Error> {
    let response = post(&url, &body.to_string()).await.map_err(js_error)?;
    if !response.ok() {
        let (status, text) = (response.status(), response.status_text());
        return Err(Error::new(format!("Failed to send data to {url}: {status} {text}")));
    }

    Ok(())
}

async fn post(url: &str, body: &str) -> Result<Response, JsValue> {
    let headers = Headers::new()?;
    headers.set("content-type", "application/json")?;

    let init = RequestInit::new();
    init.set_method("POST");
    init.set_headers(&headers);
    init.set_body(&JsValue::from_str(body));
    init.set_redirect(RequestRedirect::Manual);
    init.set_signal(Some(&AbortSignal::timeout_with_u32(DELIVERY_TIMEOUT)));

    let response: Response = runtime::await_js(fetch(url, &init)?).await?.dyn_into()?;
    if let Some(body) = response.body() {
        runtime::await_js(body.cancel()).await?;
    }

    Ok(response)
}
