//! The `pubsub` option: a JS object that carries changes between instances.
//! The engine batches, packs and filters the messages itself.

use rumble::pubsub::{Deliver, PubSubBackend};

use super::*;

#[wasm_bindgen(typescript_custom_section)]
const PUBSUB: &str = r#"
/**
 * Shares changes between server instances, so subscriptions see writes made
 * on any instance. Use `postgresPubSub` or `redisPubSub`, or implement it
 * for another broker.
 *
 * `subscribe` returns a function that stops listening.
 */
export type PubSub = {
    publish(message: string): void | Promise<void>;
    subscribe(onMessage: (message: string) => void): (() => void) | Promise<() => void> | void;
};
"#;

#[wasm_bindgen]
extern "C" {
    /// `{ publish, subscribe }`, of whatever class.
    #[derive(Clone)]
    #[wasm_bindgen(is_type_of = JsValue::is_object)]
    pub type PubSub;

    #[wasm_bindgen(method, catch)]
    fn publish(this: &PubSub, message: &str) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn subscribe(this: &PubSub, on_message: JsValue) -> Result<JsValue, JsValue>;

    /// The text JS prints for a value, e.g. `Error: no broker`.
    #[wasm_bindgen(catch, js_name = String)]
    fn js_text(value: &JsValue) -> Result<String, JsValue>;
}

pub struct JsPubSub {
    pubsub: Js<PubSub>,

    /// Resolves to the function that stops listening, once subscribed.
    stop: SendWrapper<RefCell<Option<Promise>>>,
}

impl JsPubSub {
    pub fn new(pubsub: Js<PubSub>) -> Self {
        Self { pubsub, stop: SendWrapper::new(RefCell::new(None)) }
    }

    /// Stops listening.
    pub fn close(&self) -> Promise {
        let stop = self.stop.borrow().clone();

        wasm_bindgen_futures::future_to_promise(async move {
            if let Some(stop) = stop
                // a failed subscribe was reported already
                && let Ok(stop) = wasm_bindgen_futures::JsFuture::from(stop).await
                && let Ok(stop) = stop.dyn_into::<Function>()
            {
                stop.call0(&JsValue::UNDEFINED)?;
            }

            Ok(JsValue::UNDEFINED)
        })
    }
}

#[async_trait::async_trait]
impl PubSubBackend for JsPubSub {
    /// Waits for the end of the tick: its changes go out together.
    async fn collect(&self) {
        SendWrapper::new(async {
            let _ = runtime::await_js_idle(Promise::resolve(&JsValue::UNDEFINED)).await;
        })
        .await
    }

    async fn publish(&self, message: String) -> Result<(), rumble::Error> {
        SendWrapper::new(async {
            // a broker may take long to answer: not work the pump waits on
            let sent = match self.pubsub.publish(&message) {
                Ok(sent) => runtime::await_js_idle(Promise::resolve(&sent)).await,
                Err(e) => Err(e),
            };

            sent.map(|_| ()).map_err(|e| failed("publish", &e))
        })
        .await
    }

    async fn subscribe(&self, deliver: Deliver) -> Result<(), rumble::Error> {
        SendWrapper::new(async {
            let on_message = Closure::<dyn Fn(JsValue)>::new(move |message: JsValue| {
                if let Some(message) = message.as_string() {
                    deliver(&message);
                    runtime::pump();
                }
            });

            // JS owns the callback from here on and frees it with the subscription
            let stop = self.pubsub.subscribe(on_message.into_js_value()).map_err(|e| failed("subscribe", &e))?;
            let stop = Promise::resolve(&stop);
            *self.stop.borrow_mut() = Some(stop.clone());

            runtime::await_js_idle(stop).await.map(|_| ()).map_err(|e| failed("subscribe", &e))
        })
        .await
    }
}

fn failed(what: &str, e: &JsValue) -> rumble::Error {
    let e = js_text(e).unwrap_or_else(|_| format!("{e:?}"));
    rumble::Error::new(format!("pubsub {what} failed: {e}"))
}
