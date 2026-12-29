//! Subscriptions as an app reads them in process: with `next()`.

use std::cell::Cell;
use std::rc::Rc;

use async_graphql::Response;
use futures_channel::mpsc::Receiver;
use futures_util::StreamExt;
use futures_util::future::AbortHandle;
use futures_util::stream::BoxStream;
use js_sys::Promise;
use tokio::sync::Mutex;
use wasm_bindgen::prelude::*;

use super::ahead::one_ahead;
use crate::convert::to_js;
use crate::runtime;

/// A running subscription. It stops when JS lets go of it (garbage collected),
/// so what feeds it and its pending reads must not hold it.
#[wasm_bindgen]
pub struct Subscription {
    /// Locked by the reads, one after the other.
    responses: Rc<Mutex<Receiver<Response>>>,

    closed: Rc<Cell<bool>>,
    abort: AbortHandle,
}

impl Subscription {
    pub(super) fn new(responses: BoxStream<'static, Response>) -> Self {
        let (abort, responses) = one_ahead(responses);
        Self { responses: Rc::new(Mutex::new(responses)), closed: Rc::default(), abort }
    }
}

#[wasm_bindgen]
impl Subscription {
    /// The next response; `undefined` once the subscription ended.
    #[wasm_bindgen(unchecked_return_type = "Promise<GraphQLResponse | undefined>")]
    pub fn next(&self) -> Promise {
        let (responses, closed) = (self.responses.clone(), self.closed.clone());

        runtime::spawn(async move {
            let response = responses.lock().await.next().await;
            response.filter(|_| !closed.get()).map_or(Ok(JsValue::UNDEFINED), |response| to_js(&response))
        })
    }

    /// Stops the subscription and drops what was not read.
    pub fn close(&self) {
        self.closed.set(true);
        self.abort.abort();
        runtime::pump();
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.close();
    }
}
