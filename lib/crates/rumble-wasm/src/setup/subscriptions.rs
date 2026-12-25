//! The app's own subscription fields, whose events come from an async iterable.

use std::rc::Rc;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use js_sys::{Array, Function, Promise, Reflect, Symbol};
use rumble_core::{Builder, Error, ResolveParams, SubscriptionDef};
use send_wrapper::SendWrapper;
use serde_json::Value;
use wasm_bindgen::prelude::*;
use web_sys::AbortController;

use super::Shared;
use super::fields::{Signature, read_result, returned_rows, signature};
use crate::call::{ctx_js, promised};
use crate::convert::to_js;
use crate::errors::{err, js_error};
use crate::tools::Session;
use crate::{config, js, runtime};

/// A subscription field: `subscribe(args, ctx, session, signal)` returns an
/// async iterable of events, or a promise of one; `signal` aborts when the
/// subscription stops.
pub(super) fn subscription_field(
    b: &Builder,
    shared: &Rc<Shared>,
    name: String,
    config: &JsValue,
) -> Result<SubscriptionDef, JsValue> {
    let subscribe = config::function(config, "subscribe", &format!("subscription field \"{name}\""))?;
    let Signature { output, args, description } = signature(b, &name, config)?;
    let rows = returned_rows(&output);
    let host = SendWrapper::new((subscribe, shared.clone()));

    let subscribe = move |params: ResolveParams| {
        let (subscribe, shared) = &*host;
        let columns = shared.tables.columns.clone();
        let source = Source::start(subscribe, shared, params);
        events(source, move |event| read_result(&columns, rows, event))
    };

    Ok(SubscriptionDef { name, output, args, arg_descriptions: vec![], description, subscribe: Arc::new(subscribe) })
}

/// Where the events of one subscriber come from.
struct Source {
    /// What `subscribe` returned or threw.
    events: Result<Events, JsValue>,

    /// Tells the app that nobody listens any more. Not every runtime has one.
    abort: Option<AbortController>,
}

#[derive(Clone)]
enum Events {
    /// The iterator of an async iterable.
    Iterator(JsValue),

    /// A promise of an async iterable.
    Later(Promise),
}

/// Aborts the subscription's signal, so a pending `await` in a generator can
/// give up, and calls the iterator's `return()`.
impl Drop for Source {
    fn drop(&mut self) {
        if let Some(abort) = &self.abort {
            abort.abort();
        }

        if let Ok(Events::Iterator(iterator)) = &self.events
            && let Some(end) = js::method(iterator, "return")
            && let Ok(ended) = end.call0(iterator).and_then(|ended| ended.dyn_into::<Promise>())
        {
            // a generator stuck in an await rejects or never settles: fine
            runtime::ignore(ended);
        }
    }
}

impl Source {
    fn start(subscribe: &Function, shared: &Rc<Shared>, params: ResolveParams) -> Self {
        let abort = AbortController::new().ok();
        let signal = abort.as_ref().map_or(JsValue::UNDEFINED, |abort| abort.signal().into());

        let started = to_js(&params.args).and_then(|args| {
            let session = Session { inner: params.session.clone(), shared: shared.clone() };
            let args = Array::of4(&args, &ctx_js(&params.session.ctx()), &session.into(), &signal);
            subscribe.apply(&JsValue::UNDEFINED, &args)
        });

        let events = started.and_then(|started| match promised(&started)? {
            Some(promise) => Ok(Events::Later(promise)),
            None => iterator_of(&started).map(Events::Iterator),
        });

        Self { events, abort }
    }

    /// The next event; nothing when the last one was read.
    async fn next(&mut self) -> Result<Option<JsValue>, JsValue> {
        let iterator = match self.events.clone()? {
            Events::Iterator(iterator) => iterator,
            Events::Later(promise) => {
                let iterator = iterator_of(&runtime::await_js_idle(promise).await?)?;
                self.events = Ok(Events::Iterator(iterator.clone()));
                iterator
            }
        };

        let next = js::method(&iterator, "next").ok_or_else(not_iterable)?;
        let mut result = next.call0(&iterator)?;
        if let Some(promise) = promised(&result)? {
            // an event may be long in coming
            result = runtime::await_js_idle(promise).await?;
        }

        if !result.is_object() {
            return Err(not_iterable());
        }

        let done = js::get(&result, "done")?.is_truthy();
        if done { Ok(None) } else { js::get(&result, "value").map(Some) }
    }
}

fn iterator_of(iterable: &JsValue) -> Result<JsValue, JsValue> {
    if !iterable.is_object() {
        return Err(not_iterable());
    }

    let iterator = Reflect::get(iterable, &Symbol::async_iterator())?.dyn_into::<Function>();
    iterator.map_err(|_| not_iterable())?.call0(iterable)
}

fn not_iterable() -> JsValue {
    err("rumble: `subscribe` has to return an async iterable, e.g. of an `async function*`")
}

/// The events until the last or the first error, each through `read`.
fn events(
    source: Source,
    read: impl Fn(&JsValue) -> Result<Value, JsValue> + 'static,
) -> BoxStream<'static, Result<Value, Error>> {
    let events = stream::unfold((Some(source), read), |(source, read)| async move {
        let mut source = source?;
        let event = source.next().await.and_then(|event| event.map(|event| read(&event)).transpose());

        match event {
            Ok(Some(event)) => Some((Ok(event), (Some(source), read))),
            Ok(None) => None,
            Err(e) => Some((Err(js_error(e)), (None, read))),
        }
    });

    SendWrapper::new(events).boxed()
}
