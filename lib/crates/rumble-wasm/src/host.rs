//! What the engine uses of the JS runtime around it: globals every host has.

use std::time::Duration;

use js_sys::Function;
use rumble::engine::BoxFuture;
use tokio::sync::oneshot;
use wasm_bindgen::prelude::*;

use crate::call::boxed;
use crate::{js, runtime};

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
}

/// A timer under way. Stopped and freed when nobody waits for it any more, as for
/// the timeout of a query that was fast enough.
struct Running {
    timer: Timer,

    /// What the timer calls. No promise: a `JsFuture` frees its callbacks when
    /// its promise settles, and that of a stopped timer never does.
    _on_time: Closure<dyn FnMut()>,
}

impl Running {
    fn start(ms: f64, on_time: impl FnOnce() + 'static) -> Self {
        let on_time = Closure::once(on_time);
        let timer = set_timeout(on_time.as_ref().unchecked_ref(), ms);
        // only Node, Bun and Deno have `unref`
        let _ = timer.unref();
        Self { timer, _on_time: on_time }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        clear_timeout(&self.timer);
    }
}

/// The timer for query timeouts, subscription lifetimes, debouncing and keep-alives. It
/// doesn't keep the process alive.
pub fn sleep(d: Duration) -> BoxFuture<()> {
    boxed(async move {
        // longer than setTimeout's limit would fire at once
        let ms = d.as_millis().min(i32::MAX as u128) as f64;
        let (fired, is_time) = oneshot::channel();
        let _running = Running::start(ms, move || {
            let _ = fired.send(());
            runtime::pump();
        });

        let _ = is_time.await;
    })
}

/// A module of Node, where the runtime has them.
pub(crate) fn node_module(name: &str) -> Option<JsValue> {
    let process = js::get(&js_sys::global(), "process").ok()?;
    js::method(&process, "getBuiltinModule")?.call1(&process, &name.into()).ok()
}
