//! The options of `rumble()` that aren't plain data: callbacks and host
//! functions. Their TypeScript types are generated from these structs.

use std::time::Duration;

use rumble::Toggle;
use serde::{Deserialize, Deserializer};
use wasm_bindgen::JsCast;

use super::*;

type Sleep = Arc<dyn Fn(Duration) -> BoxFuture<()> + Send + Sync>;

/// A JS value kept as it is, e.g. a callback. Doesn't work inside
/// `#[serde(flatten)]` or `#[serde(untagged)]`, which copy the value first.
#[derive(Clone)]
pub struct Js<T>(SendWrapper<T>);

impl<'de, T: JsCast> Deserialize<'de> for Js<T> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        serde_wasm_bindgen::preserve::deserialize(de).map(|v| Js(SendWrapper::new(v)))
    }
}

impl<T> std::ops::Deref for Js<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// What the engine reads from the options of `rumble()` besides the data
/// ([`rumble::Options`]): the callbacks, and what the TS package adds. The
/// latter is required (if need be as `undefined`).
#[derive(Deserialize, tsify::Tsify)]
#[serde(rename_all = "camelCase")]
pub struct JsOptions {
    /// Sees every internal error (default: logs with `console.error`).
    #[tsify(optional, type = "(message: string, info: { traceId?: string }) => void")]
    pub on_error: Option<Js<Function>>,

    /// Sees every MCP tool call.
    #[tsify(optional, type = "(call: any, context: any) => void")]
    pub on_mcp_call: Option<Js<Function>>,

    /// Tells AI callers apart; requests over MCP always are.
    #[serde(rename = "isAI")]
    #[tsify(optional, type = "(context: any) => boolean")]
    pub is_ai: Option<Js<Function>>,

    /// Shares changes with other instances.
    #[tsify(
        optional,
        type = "{ publish(message: string): unknown; subscribe(onMessage: (message: string) => void): unknown }"
    )]
    pub pubsub: Option<Js<pubsub::PubSub>>,

    #[tsify(optional, type = "boolean | { webhooks?: Toggle<WebhookOptions> }")]
    pub rest: Option<Toggle<RestCallbacks>>,

    /// Resolves after `ms`: the timer for subscription lifetimes, debouncing
    /// and keep-alives.
    #[tsify(type = "(ms: number) => Promise<void>")]
    pub sleep: Js<Function>,

    /// Makes a random id, for this instance and for webhook subscriptions.
    /// Rust has no source of randomness here.
    #[tsify(type = "() => string")]
    pub new_id: Js<Function>,

    /// How webhooks are sent by default: POSTs `body` as JSON, rejects on failure.
    #[tsify(type = "(url: string, body: unknown) => Promise<void>")]
    pub post_json: Js<Function>,

    /// Resolves to a UI file (gzipped bytes) or `undefined`: GraphiQL and the
    /// API reference, served with the API docs.
    #[tsify(type = "((name: string) => Promise<Uint8Array | undefined>) | undefined")]
    pub read_ui_asset: Option<Js<Function>>,

    #[tsify(type = "Telemetry | undefined")]
    pub telemetry: Option<Telemetry>,
}

/// The part of the REST options that holds callbacks.
#[derive(Default, Deserialize)]
pub struct RestCallbacks {
    webhooks: Option<Toggle<WebhookOptions>>,
}

/// Configures webhook subscriptions (`rest: { webhooks: { ... } }`).
#[derive(Default, Deserialize, tsify::Tsify)]
#[serde(rename_all = "camelCase")]
pub struct WebhookOptions {
    /// Ends each webhook subscription after this many seconds.
    #[tsify(optional, type = "number")]
    pub max_subscription_webhook_lifetime_seconds: Option<f64>,

    /// Sends a last message to the webhook when its subscription ends.
    ///
    /// @example
    /// ```ts
    /// terminationMessage: (reason) => ({ reason, at: Date.now() }),
    /// ```
    #[tsify(optional, type = "boolean | string | ((reason: string) => unknown)")]
    pub termination_message: Option<Js<JsValue>>,

    /// Delivers a message to the webhook URL. Throw to end the subscription.
    ///
    /// @default a JSON `POST` with `fetch`
    #[tsify(optional, type = "(url: string, body: unknown) => Promise<void>")]
    pub send: Option<Js<Function>>,
}

/// Receives the engine's spans.
#[derive(Deserialize, tsify::Tsify)]
#[serde(rename_all = "camelCase")]
pub struct Telemetry {
    /// Starts a span and returns its id.
    #[tsify(type = "(parent: number | null, name: string, attributes: Record<string, unknown>) => number")]
    pub start: Js<Function>,

    #[tsify(type = "(id: number, attributes: Record<string, unknown>) => void")]
    pub set: Js<Function>,

    #[tsify(type = "(id: number, error: string | null) => void")]
    pub end: Js<Function>,

    /// The trace of a running span, for error reports.
    #[tsify(type = "(id: number) => string | undefined")]
    pub trace_id: Js<Function>,

    pub include_document: bool,
    pub include_variables: bool,
}

impl JsOptions {
    /// Returns the pubsub, for closing it.
    pub fn apply(self, mut data: rumble::Options, b: &mut Builder) -> Option<Arc<pubsub::JsPubSub>> {
        let sleep = sleep(self.sleep);
        let api_docs = *data.api_docs.get_or_insert_with(in_development);
        b.configure(data);

        if let Some(webhooks) = self.rest.and_then(Toggle::options).and_then(|r| r.webhooks).and_then(Toggle::options)
            && let Some(rest) = &mut b.http.rest
        {
            rest.webhooks = Some(webhooks.config(sleep.clone(), self.new_id.clone(), self.post_json));
        }

        // before the telemetry, which tells engines apart by it
        b.instance = new_id(&self.new_id);
        b.sleep = Some(sleep);
        // shared query subscriptions run as background tasks of the runtime
        b.spawn = Some(Arc::new(runtime::spawn_detached));
        b.schema.errors.report = Some(report(self.on_error));
        b.on_mcp_call = self.on_mcp_call.map(on_mcp_call);
        b.ai_detect = self.is_ai.map(is_ai);
        b.ui_assets = self.read_ui_asset.filter(|_| api_docs).map(read_ui_asset);

        if let Some(telemetry) = self.telemetry {
            b.telemetry.include_document = telemetry.include_document;
            b.telemetry.include_variables = telemetry.include_variables;
            tracing_js::register(&b.instance, telemetry);
        }

        let pubsub = self.pubsub.map(|p| Arc::new(pubsub::JsPubSub::new(p)));
        b.pubsub = pubsub.clone().map(|p| p as Arc<dyn rumble::pubsub::PubSubBackend>);
        pubsub
    }
}

/// The options that are data. Read as JSON, which leaves out nested fields
/// that are `undefined` (they mean the default) or functions.
pub fn data(options: &JsValue) -> Result<rumble::Options, JsValue> {
    let mut data = serde_json::to_value(rumble::Options::default()).map_err(err)?;

    for (name, value) in data.as_object_mut().into_iter().flatten() {
        *value = js_to_json(&Reflect::get(options, &JsValue::from_str(name))?)?;
    }

    serde_json::from_value(data).map_err(err)
}

/// Whether `NODE_ENV` is `development`, where the runtime has it.
fn in_development() -> bool {
    ["process", "env", "NODE_ENV"]
        .iter()
        .try_fold(js_sys::global().into(), |value: JsValue, key| Reflect::get(&value, &JsValue::from_str(key)))
        .is_ok_and(|env| env == "development")
}

fn new_id(f: &Function) -> String {
    f.call0(&JsValue::NULL).ok().and_then(|v| v.as_string()).unwrap_or_default()
}

impl WebhookOptions {
    fn config(self, sleep: Sleep, id: Js<Function>, post_json: Js<Function>) -> rumble::WebhookConfig {
        let send = self.send.unwrap_or(post_json);

        rumble::WebhookConfig {
            send: Arc::new(move |url: String, body: serde_json::Value| {
                let send = send.clone();

                boxed(async move {
                    let body = json_to_js(&body).map_err(|e| rumble::Error::new(format!("{e:?}")))?;

                    call_js(&send, &Array::of2(&JsValue::from_str(&url), &body))
                        .await
                        .map(|_| ())
                        .map_err(|e| rumble::Error::new(format!("{e:?}")))
                })
            }),
            spawn: Arc::new(runtime::spawn_detached),
            sleep,
            new_id: Arc::new(move || new_id(&id)),
            max_lifetime: self
                .max_subscription_webhook_lifetime_seconds
                .map(|s| Duration::from_millis((s * 1000.0) as u64)),
            termination: self.termination_message.and_then(termination_message),
        }
    }
}

fn termination_message(value: Js<JsValue>) -> Option<rumble::Termination> {
    if let Some(f) = value.dyn_ref::<Function>() {
        let f = SendWrapper::new(f.clone());

        return Some(rumble::Termination::Custom(Arc::new(move |reason: &str| {
            f.call1(&JsValue::NULL, &JsValue::from_str(reason))
                .ok()
                .and_then(|v| js_to_json(&v).ok())
                .unwrap_or(serde_json::Value::Null)
        })));
    }

    if let Some(text) = value.as_string() {
        return Some(rumble::Termination::Text(text));
    }

    value.is_truthy().then_some(rumble::Termination::Reason)
}

fn sleep(f: Js<Function>) -> Sleep {
    Arc::new(move |d: Duration| {
        let f = f.clone();

        boxed(async move {
            if let Ok(p) = f.call1(&JsValue::NULL, &JsValue::from_f64(d.as_millis() as f64))
                && let Ok(p) = p.dyn_into::<Promise>()
            {
                let _ = runtime::await_js_idle(p).await;
            }
        })
    })
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error, variadic)]
    fn console_error(args: &Array);
}

/// Reports errors to `on_error`, or logs them.
fn report(on_error: Option<Js<Function>>) -> Arc<dyn Fn(&rumble::Error) + Send + Sync> {
    Arc::new(move |e| {
        // reports run inside the operation's span
        let trace_id = tracing_js::current_trace_id();

        let Some(f) = &on_error else {
            let args = Array::of2(&"rumble:".into(), &e.message().into());
            if let Some(id) = trace_id {
                args.push(&format!("(trace {id})").into());
            }

            return console_error(&args);
        };

        let info = js_sys::Object::new();
        if let Some(id) = trace_id {
            let _ = Reflect::set(&info, &JsValue::from_str("traceId"), &JsValue::from_str(&id));
        }

        let _ = f.call2(&JsValue::NULL, &JsValue::from_str(e.message()), &info);
    })
}

fn on_mcp_call(f: Js<Function>) -> rumble::McpCallHook {
    Arc::new(move |call: rumble::McpCall, ctx: &rumble::Ctx| {
        let info = js_sys::Object::new();
        let set = |k: &str, v: &JsValue| {
            let _ = Reflect::set(&info, &JsValue::from_str(k), v);
        };

        set("tool", &JsValue::from_str(&call.tool));
        set("arguments", &json_to_js(&call.arguments).unwrap_or(JsValue::NULL));
        set("outcome", &JsValue::from_str(call.outcome));

        if let Some(e) = &call.error {
            set("error", &JsValue::from_str(e));
        }

        let _ = f.call2(&JsValue::NULL, &info, &ctx_js(ctx));
    })
}

fn is_ai(f: Js<Function>) -> rumble::AiDetect {
    Arc::new(move |ctx: &rumble::Ctx| f.call1(&JsValue::NULL, &ctx_js(ctx)).map(|v| v.is_truthy()).unwrap_or(false))
}

fn read_ui_asset(f: Js<Function>) -> Arc<dyn Fn(String) -> BoxFuture<Option<Vec<u8>>> + Send + Sync> {
    Arc::new(move |name| {
        let f = f.clone();

        boxed(async move {
            let file = call_js(&f, &Array::of1(&JsValue::from_str(&name))).await.ok()?;
            file.dyn_into::<js_sys::Uint8Array>().ok().map(|a| a.to_vec())
        })
    })
}
