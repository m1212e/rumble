//! The async context of a request: what an `AsyncLocalStorage` of the app holds.
//!
//! JS hands it on from promise to promise, while the tasks of all requests run
//! from one [`pump`](crate::runtime::pump), in the context of whoever called
//! it. So a task keeps the context it was started in, and runs in it. Its
//! statements do as well: Toasty runs them on other tasks, so [`callers`] tells
//! the driver which scope is theirs.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use js_sys::{Array, Function, Reflect};
use wasm_bindgen::prelude::*;

use crate::js;

#[wasm_bindgen]
extern "C" {
    /// What `AsyncLocalStorage.snapshot()` returns: a function that calls
    /// another one in the context of then.
    #[derive(Clone)]
    type Snapshot;

    #[wasm_bindgen(method, catch, js_name = call)]
    fn run(this: &Snapshot, this_arg: &JsValue, f: &mut dyn FnMut()) -> Result<(), JsValue>;
}

thread_local! {
    static STORAGE_CLASS: Option<JsValue> = storage_class();

    /// The scopes of all futures held, by their number.
    static HELD: RefCell<HashMap<u64, Scope>> = RefCell::default();

    /// The one that runs, and the last number given.
    static RUNNING: Cell<Option<u64>> = const { Cell::new(None) };
    static LAST: Cell<u64> = const { Cell::new(0) };
}

/// What tells the driver the scope of each statement. `apart`: the host's own
/// driver may ask another database for each.
pub(crate) fn callers(apart: bool) -> Option<rumble_core::Callers> {
    let supported = STORAGE_CLASS.with(Option::is_some);
    supported.then(|| rumble_core::Callers { current: Arc::new(|| RUNNING.get()), apart })
}

/// The class `AsyncLocalStorage`, in runtimes that have it.
fn storage_class() -> Option<JsValue> {
    let global = js_sys::global();
    let class = js::get(&global, "AsyncLocalStorage").ok().filter(JsValue::is_function);

    class.or_else(|| {
        let process = js::get(&global, "process").ok()?;
        let hooks = js::method(&process, "getBuiltinModule")?.call1(&process, &"node:async_hooks".into()).ok()?;
        js::get(&hooks, "AsyncLocalStorage").ok().filter(JsValue::is_function)
    })
}

#[derive(Clone)]
pub(crate) struct Scope(Option<Snapshot>);

impl Scope {
    /// The context of the running code.
    pub(crate) fn current() -> Self {
        Self(STORAGE_CLASS.with(|class| {
            let class = class.as_ref()?;
            let snapshot: Function = Reflect::get(class, &"snapshot".into()).ok()?.dyn_into().ok()?;
            snapshot.apply(class, &Array::new()).ok().map(JsCast::unchecked_into)
        }))
    }

    /// The context of the task that runs, if it is one of ours.
    pub(crate) fn running() -> Option<Self> {
        RUNNING.get().and_then(Self::numbered)
    }

    /// That of the caller `number`, while it still runs.
    pub(crate) fn numbered(number: u64) -> Option<Self> {
        HELD.with_borrow(|held| held.get(&number).cloned())
    }

    /// Calls `f` in this context.
    pub(crate) fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        let Some(snapshot) = &self.0 else { return f() };

        let (mut f, mut result) = (Some(f), None);
        let called = snapshot.run(&JsValue::UNDEFINED, &mut || result = f.take().map(|f| f()));

        match (called, result) {
            (Ok(()), Some(result)) => result,
            // a panic of `f`, which passes through JS on its way
            (called, _) => wasm_bindgen::throw_val(called.err().unwrap_or_default()),
        }
    }

    /// `future`, run in this context.
    pub(crate) fn hold<F: Future>(self, future: F) -> Scoped<F> {
        let number = LAST.get() + 1;
        LAST.set(number);
        HELD.with_borrow_mut(|held| held.insert(number, self.clone()));
        Scoped { scope: self, number, future: Some(Box::pin(future)) }
    }
}

/// See [`Scope::hold`].
pub(crate) struct Scoped<F> {
    scope: Scope,
    number: u64,

    /// Nothing only while it is dropped.
    future: Option<Pin<Box<F>>>,
}

impl<F: Future> Future for Scoped<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let Self { scope, number, future } = &mut *self;
        let Some(future) = future else { return Poll::Pending };
        let outer = RUNNING.replace(Some(*number));
        let polled = scope.run(|| future.as_mut().poll(cx));
        RUNNING.set(outer);
        polled
    }
}

/// Dropping a future may call the app, too: it ends the iterator behind a
/// subscription.
impl<F> Drop for Scoped<F> {
    fn drop(&mut self) {
        let future = self.future.take();
        self.scope.run(|| drop(future));
        let scope = HELD.with_borrow_mut(|held| held.remove(&self.number));
        drop(scope);
    }
}
