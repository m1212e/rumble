//! The built engine.

use std::rc::Rc;
use std::sync::Arc;

use js_sys::Promise;
use wasm_bindgen::prelude::*;

use crate::setup::{Announced, Shared};
use crate::{crash, pubsub, runtime, tracing_js};

#[wasm_bindgen]
pub struct Engine {
    pub(crate) engine: rumble::engine::Engine,

    /// To close it with the engine.
    pub(crate) pubsub: Option<Arc<pubsub::JsPubSub>>,

    pub(crate) shared: Rc<Shared>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        tracing_js::unregister(self.engine.instance());
        crash::unregister(self.engine.instance());
    }
}

#[wasm_bindgen]
impl Engine {
    pub fn sdl(&self) -> String {
        self.engine.sdl()
    }

    /// The primary key fields of every table's object type, as JSON.
    #[wasm_bindgen(js_name = primaryKeys)]
    pub fn primary_keys(&self) -> String {
        serde_json::json!(self.engine.primary_keys()).to_string()
    }

    /// An OpenAPI 3 description of the REST routes, as JSON.
    pub fn openapi(&self) -> String {
        self.engine.openapi().to_string()
    }

    /// Announces that rows of `table` changed outside the engine, so query
    /// subscriptions reading it run again. Forwarded like the engine's own writes.
    pub fn changed(&self, table: &str) {
        self.engine.changed(table);
        runtime::pump();
    }

    /// Announces a change of these rows of `table` (`kind`: insert, update
    /// or delete; `keys`: primary keys, arrays for composite ones).
    #[wasm_bindgen(js_name = changedRows)]
    pub fn changed_rows(&self, table: &str, kind: &str, keys: JsValue) -> Result<(), JsValue> {
        match self.shared.tables.announced(table, kind, keys)? {
            Announced::Rows(kind, keys) => self.engine.changed_rows(table, kind, keys),
            Announced::Any => self.engine.changed(table),
        }

        runtime::pump();
        Ok(())
    }

    /// Subscriptions running now, e.g. to watch for leaks.
    #[wasm_bindgen(js_name = activeSubscriptions)]
    pub fn active_subscriptions(&self) -> usize {
        self.engine.active_subscriptions()
    }

    /// Groups of equal query subscriptions sharing their runs now.
    #[wasm_bindgen(js_name = sharedSubscriptionGroups)]
    pub fn shared_subscription_groups(&self) -> usize {
        self.engine.shared_subscription_groups()
    }

    /// Ends the webhook subscriptions and stops listening to the pubsub.
    #[wasm_bindgen(unchecked_return_type = "Promise<void>")]
    pub fn close(&self) -> Promise {
        let (engine, pubsub) = (self.engine.clone(), self.pubsub.clone());
        runtime::spawn(async move {
            engine.close().await;
            match pubsub {
                Some(pubsub) => runtime::await_js(pubsub.close()).await,
                None => Ok(JsValue::UNDEFINED),
            }
        })
    }
}
