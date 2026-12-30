//! The end of an engine that broke.
//!
//! Wasm doesn't unwind, so a panic leaves the engine in the middle of what it
//! did. No request can be answered after that, and those under way would never
//! settle. So the process ends, for whoever runs it to start it anew. Where that
//! is impossible, every request fails.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Once;

use js_sys::Function;
use rumble::engine::Error;
use tokio::sync::watch;
use wasm_bindgen::prelude::*;

use crate::errors::{err, error_text};
use crate::js::{self, Js};
use crate::options::report_error;

thread_local! {
    static CRASHED: watch::Sender<bool> = watch::Sender::new(false);

    /// The last panic. JS only gets to see that there was one.
    static PANIC: RefCell<Option<String>> = const { RefCell::new(None) };

    /// The `onError` of each engine, by its instance.
    static ON_ERROR: RefCell<HashMap<String, Js<Function>>> = RefCell::default();
}

/// Has panics print where they happened.
pub fn watch_panics() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        std::panic::set_hook(Box::new(|panic| {
            PANIC.set(Some(panic.to_string()));
            console_error_panic_hook::hook(panic);
        }));
    });
}

/// Tells `on_error` of a crash, too.
pub fn register(instance: &str, on_error: Js<Function>) {
    ON_ERROR.with_borrow_mut(|all| all.insert(instance.to_owned(), on_error));
}

pub fn unregister(instance: &str) {
    ON_ERROR.with_borrow_mut(|all| all.remove(instance));
}

pub fn has_crashed() -> bool {
    CRASHED.with(|crashed| *crashed.borrow())
}

/// Resolves once the engine has crashed, to the error of every operation. It
/// doesn't say why, as a panic can quote rows.
pub async fn crashed() -> JsValue {
    let mut crashed = CRASHED.with(watch::Sender::subscribe);
    let _ = crashed.wait_for(|crashed| *crashed).await;
    err("rumble: the engine crashed, restart the process; its log says why")
}

/// Reports a crash and ends the process. `thrown` is what JS caught.
///
/// It doesn't throw instead, as a host may go on after an uncaught exception, nor
/// wait for an `onError` that takes its time: until then every request fails.
pub fn crash(thrown: &JsValue) {
    CRASHED.with(|crashed| crashed.send_replace(true));

    let error = |reason: &str| Error::internal(format!("rumble: the engine crashed: {reason}"));
    let thrown = error_text(thrown);
    // a panic is in the log already
    report_error(None, &error(&thrown), None);

    let reason = PANIC.take().unwrap_or(thrown);
    for on_error in ON_ERROR.with_borrow(|all| all.values().cloned().collect::<Vec<_>>()) {
        report_error(Some(&on_error), &error(&reason), None);
    }

    exit();
}

/// Ends the process where there is one. The `process.exit` of Cloudflare Workers
/// only cancels the request that runs.
fn exit() {
    let global = js_sys::global();
    let get = |object: &str, key: &str| js::get(&js::get(&global, object)?, key);
    if get("navigator", "userAgent").is_ok_and(|agent| agent == "Cloudflare-Workers") {
        return;
    }

    if let Ok(exit) = get("process", "exit")
        && let Some(exit) = exit.dyn_ref::<Function>()
    {
        let process = js::get(&global, "process").unwrap_or_default();
        let _ = exit.call1(&process, &1.into());
    }
}
