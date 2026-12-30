//! Calling the functions of the app.

use std::future::Future;

use js_sys::{Array, Function, Promise};
use rumble::engine::BoxFuture;
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::{js, runtime};

/// The request context as the engine carries it.
pub(crate) type Ctx = SendWrapper<JsValue>;

pub(crate) fn ctx_js(ctx: &rumble::engine::Ctx) -> JsValue {
    ctx.downcast_ref::<Ctx>().map(|c| (**c).clone()).unwrap_or(JsValue::UNDEFINED)
}

/// Calls a JS function and awaits its result, see [`settled`].
pub(crate) async fn call_js(f: &Function, args: &Array) -> Result<JsValue, JsValue> {
    settled(f.apply(&JsValue::UNDEFINED, args)?).await
}

/// Calls a function as the method of `object` and awaits its result.
pub(crate) async fn call_method(f: &Function, object: &JsValue) -> Result<JsValue, JsValue> {
    settled(f.call0(object)?).await
}

/// What `await value` gives in JS.
pub(crate) async fn settled(value: JsValue) -> Result<JsValue, JsValue> {
    match promised(&value)? {
        Some(promise) => runtime::await_js(promise).await,
        None => Ok(value),
    }
}

/// The promise to wait for when `value` is one, or an object to `await` like
/// one (a Drizzle query).
pub(crate) fn promised(value: &JsValue) -> Result<Option<Promise>, JsValue> {
    if let Some(promise) = value.dyn_ref::<Promise>() {
        return Ok(Some(promise.clone()));
    }

    let thenable = js::get(value, "then")?.is_function();
    Ok(thenable.then(|| Promise::resolve(value)))
}

/// Calls a function of the app that only watches, e.g. `onError`. The request
/// goes on when it fails, now or later; `what` then says in the log what it
/// was called for.
pub(crate) fn notify(f: &Function, args: &Array, what: String) {
    let failed = move |e: JsValue| web_sys::console::error_2(&format!("rumble: {what} failed:").into(), &e);

    match f.apply(&JsValue::UNDEFINED, args).and_then(|answer| promised(&answer)) {
        Ok(None) => {}
        Ok(Some(promise)) => spawn_local(async move {
            if let Err(e) = JsFuture::from(promise).await {
                failed(e);
            }
        }),
        Err(e) => failed(e),
    }
}

/// A future of the one thread wasm has, where the engine asks for a `Send` one.
pub(crate) fn boxed<T: 'static>(f: impl Future<Output = T> + 'static) -> BoxFuture<T> {
    Box::pin(SendWrapper::new(f))
}
