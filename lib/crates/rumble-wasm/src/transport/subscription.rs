//! Subscriptions as an app reads them in process: with `next()`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use async_graphql::Response;
use futures_util::StreamExt;
use futures_util::future::{AbortHandle, Abortable};
use futures_util::stream::BoxStream;
use js_sys::{Function, Promise};
use wasm_bindgen::prelude::*;

use crate::convert::to_js;
use crate::runtime;

/// The responses of a running subscription that nobody read yet, or the reads
/// that wait for one.
#[derive(Default)]
struct Inbox {
    responses: VecDeque<Response>,
    reads: VecDeque<Function>,
    ended: bool,
}

impl Inbox {
    fn end(inbox: &RefCell<Self>) {
        inbox.borrow_mut().ended = true;
        let reads = std::mem::take(&mut inbox.borrow_mut().reads);
        for resolve in reads {
            let _ = resolve.call0(&JsValue::NULL);
        }
    }
}

/// A running subscription. It stops when JS lets go of it (garbage collected),
/// so what feeds the inbox must not hold it.
#[wasm_bindgen]
pub struct Subscription {
    inbox: Rc<RefCell<Inbox>>,
    abort: AbortHandle,
}

impl Subscription {
    pub(super) fn new(responses: BoxStream<'static, Response>) -> Self {
        let inbox = Rc::new(RefCell::new(Inbox::default()));
        let (abort, registration) = AbortHandle::new_pair();
        let mut responses = Abortable::new(responses, registration);

        let filled = inbox.clone();
        runtime::spawn_detached(async move {
            while let Some(response) = responses.next().await {
                let read = filled.borrow_mut().reads.pop_front();
                match read {
                    Some(resolve) => {
                        let value = to_js(&response).unwrap_or_else(|e| e);
                        let _ = resolve.call1(&JsValue::NULL, &value);
                    }
                    None => filled.borrow_mut().responses.push_back(response),
                }
            }

            Inbox::end(&filled);
        });

        Self { inbox, abort }
    }
}

#[wasm_bindgen]
impl Subscription {
    /// The next response; `undefined` once the subscription ended.
    #[wasm_bindgen(unchecked_return_type = "Promise<GraphQLResponse | undefined>")]
    pub fn next(&self) -> Result<Promise, JsValue> {
        let mut inbox = self.inbox.borrow_mut();
        if let Some(response) = inbox.responses.pop_front() {
            return Ok(Promise::resolve(&to_js(&response)?));
        }

        if inbox.ended {
            return Ok(Promise::resolve(&JsValue::UNDEFINED));
        }

        Ok(Promise::new(&mut |resolve, _| inbox.reads.push_back(resolve)))
    }

    /// Stops the subscription and drops what was not read.
    pub fn close(&self) {
        self.inbox.borrow_mut().responses.clear();
        Inbox::end(&self.inbox);
        self.abort.abort();
        runtime::pump();
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.close();
    }
}
