//! Driving Toasty's tokio tasks from the JS event loop.
//!
//! Toasty spawns a tokio task per pooled connection, so a tokio runtime has to
//! exist in wasm too. It cannot block (that would stop the JS event loop the
//! queries resolve on), so it is *pumped*: whenever work arrives from JS or a
//! JS promise settles, `pump` runs the ready tasks until every one of them is
//! waiting on JS again, then returns to the event loop.

use std::cell::Cell;
use std::future::Future;

use js_sys::Promise;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

thread_local! {
    static RT: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime");
    /// Top-level operations started from JS and not finished yet.
    static PENDING: Cell<usize> = const { Cell::new(0) };
    /// JS promises Rust is waiting on.
    static IN_FLIGHT: Cell<usize> = const { Cell::new(0) };
    static PUMPING: Cell<bool> = const { Cell::new(false) };
    static ON_SETTLE: Closure<dyn FnMut(JsValue)> = Closure::new(|_| {
        IN_FLIGHT.with(|n| n.set(n.get() - 1));
        pump();
    });
    static ON_IDLE_SETTLE: Closure<dyn FnMut(JsValue)> = Closure::new(|_| pump());
}

/// Runs ready tasks until nothing can progress without JS.
pub fn pump() {
    if PUMPING.with(|p| p.replace(true)) {
        return;
    }

    RT.with(|rt| {
        rt.block_on(async {
            let mut idle = 0;
            for _ in 0..1_000_000 {
                tokio::task::yield_now().await;

                let pending = PENDING.with(Cell::get);
                let in_flight = IN_FLIGHT.with(Cell::get);
                // Tasks that wait on JS cannot progress until a promise
                // settles, and detached tasks (query subscriptions) may be woken by
                // channels: a few extra rounds let those run first.
                if pending == 0 || in_flight > 0 {
                    idle += 1;

                    if idle > 16 {
                        break;
                    }
                } else {
                    idle = 0;
                }
            }
        })
    });

    PUMPING.with(|p| p.set(false));
}

/// Calls `f` where tokio can spawn, then runs what it spawned.
pub fn enter<T>(f: impl FnOnce() -> T) -> T {
    let result = RT.with(|rt| {
        let _guard = rt.enter();
        f()
    });

    pump();
    result
}

/// A future for a JS promise that pumps the runtime once the promise settles.
pub fn await_js(promise: Promise) -> JsFuture {
    IN_FLIGHT.with(|n| n.set(n.get() + 1));

    // JsFuture subscribes first, so its waker fires before the pump runs.
    let future = JsFuture::from(promise.clone());
    ON_SETTLE.with(|cb| {
        let _ = promise.then2(cb, cb);
    });

    future
}

/// Like [`await_js`] for a promise that may take long or never settle (a
/// timer, an event source): not counted as work in flight, so waiting on it
/// never holds up the pump, and a promise that never settles leaves
/// nothing behind.
pub fn await_js_idle(promise: Promise) -> JsFuture {
    let future = JsFuture::from(promise.clone());
    ON_IDLE_SETTLE.with(|cb| {
        let _ = promise.then2(cb, cb);
    });

    future
}

/// Lets a promise settle unobserved, without an unhandled rejection.
pub fn ignore(promise: Promise) {
    ON_IDLE_SETTLE.with(|cb| {
        let _ = promise.then2(cb, cb);
    });
}

/// Spawns a Rust future on the runtime and hands JS a promise for its result.
pub fn spawn<F>(future: F) -> Promise
where
    F: Future<Output = Result<JsValue, JsValue>> + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    PENDING.with(|n| n.set(n.get() + 1));

    let task = send_wrapper::SendWrapper::new(async move {
        let result = future.await;
        PENDING.with(|n| n.set(n.get() - 1));

        let _ = tx.send(send_wrapper::SendWrapper::new(result));
    });

    RT.with(|rt| {
        rt.spawn(task);
    });

    pump();

    wasm_bindgen_futures::future_to_promise(async move {
        match rx.await {
            Ok(result) => result.take(),
            Err(_) => Err(JsValue::from_str("rumble engine task was dropped")),
        }
    })
}

/// Runs a Rust future on the runtime in the background. It does not keep the
/// pump busy while it waits (on changes, for example), so it must only wait
/// on JS promises, channels and timers of the engine.
pub fn spawn_detached<F>(future: F)
where
    F: Future<Output = ()> + 'static,
{
    RT.with(|rt| {
        rt.spawn(send_wrapper::SendWrapper::new(future));
    });

    pump();
}
