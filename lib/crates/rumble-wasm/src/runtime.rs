//! Driving Toasty's tokio tasks from the JS event loop.
//!
//! Toasty spawns a tokio task per pooled connection, so a tokio runtime has to
//! exist in wasm too. It cannot block (that would stop the JS event loop the
//! queries resolve on), so it is *pumped*: whenever work arrives from JS or a
//! JS promise settles, `pump` runs the ready tasks until every one of them is
//! waiting on JS again, then returns to the event loop.

use std::cell::Cell;
use std::future::Future;
use std::sync::Arc;

use js_sys::{Function, Promise};
use send_wrapper::SendWrapper;
use tokio::sync::{oneshot, watch};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, future_to_promise};

use crate::errors::{err, error_text};
use crate::host;
use crate::scope::Scope;

thread_local! {
    static RT: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime");

    /// How often tasks of ours ran, to see whether there is still work.
    static RUNS: Cell<usize> = const { Cell::new(0) };

    static PUMPING: Cell<bool> = const { Cell::new(false) };

    /// What went wrong when the runtime broke, see [`pump`].
    static CRASH: watch::Sender<Option<String>> = watch::Sender::new(None);

    static RUN_READY: Closure<dyn Fn()> = Closure::new(run_ready);

    static ON_SETTLE: Closure<dyn FnMut(JsValue)> = Closure::new(|_| pump());
}

/// Runs ready tasks until nothing can progress without JS.
///
/// Wasm doesn't unwind, so a panic of a task leaves the runtime in the middle of
/// it, as does an exception of a JS function that shouldn't throw. The runtime
/// is of no use after that. The tasks therefore run in a function that JS
/// calls: JS catches both, and all operations fail with what happened. They
/// would never settle otherwise.
pub fn pump() {
    if has_crashed() || PUMPING.replace(true) {
        return;
    }

    let run = RUN_READY.with(|run| run.as_ref().unchecked_ref::<Function>().call0(&JsValue::UNDEFINED));
    PUMPING.set(false);

    if let Err(e) = run {
        CRASH.with(|crash| crash.send_replace(Some(error_text(&e))));
    }
}

/// How many rounds to go on after the last one that ran a task of ours. Those
/// of Toasty, which hand queries to the connections, need a few in between.
const IDLE_ROUNDS: usize = 16;

fn run_ready() {
    RT.with(|rt| {
        rt.block_on(async {
            let mut idle = 0;

            // every round runs some of the ready tasks, however many there are
            while idle < IDLE_ROUNDS {
                let before = RUNS.get();
                tokio::task::yield_now().await;
                idle = if RUNS.get() == before { idle + 1 } else { 0 };
            }
        })
    });
}

fn has_crashed() -> bool {
    CRASH.with(|crash| crash.borrow().is_some())
}

/// Resolves once the runtime has crashed, to the error of every operation.
async fn crashed() -> JsValue {
    let mut crash = CRASH.with(watch::Sender::subscribe);
    let reason = crash.wait_for(Option::is_some).await.ok().and_then(|reason| reason.clone());
    err(format!("rumble: the engine crashed, restart the process: {}", reason.unwrap_or_default()))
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
/// One that never settles leaks the callbacks of its future.
pub fn await_js(promise: Promise) -> JsFuture {
    // JsFuture subscribes first, so its waker fires before the pump runs.
    let future = JsFuture::from(promise.clone());
    ignore(promise);
    future
}

/// Lets a promise settle unobserved, without an unhandled rejection.
pub fn ignore(promise: Promise) {
    ON_SETTLE.with(|cb| {
        let _ = promise.then2(cb, cb);
    });
}

/// A task of ours, which runs in the async context it is started from.
fn task<F>(future: F) -> impl Future<Output = F::Output> + Send
where
    F: Future + 'static,
{
    let mut future = Box::pin(Scope::current().hold(future));

    SendWrapper::new(std::future::poll_fn(move |cx| {
        RUNS.set(RUNS.get() + 1);
        future.as_mut().poll(cx)
    }))
}

/// Spawns a Rust future on the runtime and hands JS a promise for its result.
pub fn spawn<F>(future: F) -> Promise
where
    F: Future<Output = Result<JsValue, JsValue>> + 'static,
{
    if has_crashed() {
        return future_to_promise(async { Err(crashed().await) });
    }

    let (tx, rx) = oneshot::channel();
    let task = task(async move {
        let _ = tx.send(SendWrapper::new(future.await));
    });

    RT.with(|rt| {
        rt.spawn(task);
    });

    pump();

    future_to_promise(async move {
        tokio::select! {
            biased;
            result = rx => result.map_or_else(|_| Err(err("rumble engine task was dropped")), SendWrapper::take),
            e = crashed() => Err(e),
        }
    })
}

/// Runs a Rust future on the runtime in the background. It must only wait on JS
/// promises, channels and timers of the engine.
pub fn spawn_detached<F>(future: F)
where
    F: Future<Output = ()> + 'static,
{
    if has_crashed() {
        return;
    }

    let task = task(future);
    RT.with(|rt| {
        rt.spawn(task);
    });

    pump();
}

/// The runtime as the engine uses it, with the timers of JS.
pub fn js_runtime() -> rumble_core::Runtime {
    let runtime = rumble_core::Runtime::new(spawn_detached, host::sleep);
    rumble_core::Runtime { turn: Arc::new(|| Box::pin(SendWrapper::new(js_turn()))), ..runtime }
}

/// Lets the JS code that is ready go first, such as the resolvers of the other
/// rows. Yielding in the runtime isn't enough: it runs its tasks until they
/// wait for JS, before the next resolver gets to go on.
async fn js_turn() {
    let _ = await_js(Promise::resolve(&JsValue::UNDEFINED)).await;
}
