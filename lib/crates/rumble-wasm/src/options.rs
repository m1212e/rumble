//! The options of `rumble()` that aren't plain data: callbacks and host
//! functions. Their TypeScript types are generated from these structs.

use std::time::Duration;

use rumble::Toggle;
use serde::{Deserialize, Deserializer, Serialize};
use wasm_bindgen::JsCast;

use super::*;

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
    /// Receives unexpected errors (anything but a `RumbleError`), e.g. to send
    /// them to your error tracker.
    ///
    /// @default logs with `console.error`
    #[tsify(optional, type = "(message: string, info: ErrorInfo) => void")]
    pub on_error: Option<Js<Function>>,

    /// Sees every MCP tool call.
    #[tsify(optional, type = "(call: McpCall, context: any) => void")]
    pub on_mcp_call: Option<Js<Function>>,

    /// Tells AI callers apart; requests over MCP always are.
    #[serde(rename = "isAI")]
    #[tsify(optional, type = "(context: any) => boolean")]
    pub is_ai: Option<Js<Function>>,

    /// Shares changes between server instances so subscriptions see writes
    /// from all of them. Only needed when you run more than one instance.
    ///
    /// @example
    /// ```ts
    /// pubsub: postgresPubSub(pool),
    /// ```
    #[tsify(optional, type = "PubSub")]
    pub pubsub: Option<Js<pubsub::PubSub>>,

    /// Serves a REST API next to GraphQL. Add `webhooks` to let clients
    /// subscribe with a callback URL.
    ///
    /// @example
    /// ```ts
    /// rest: { basePath: "/api", webhooks: true },
    /// ```
    #[tsify(optional, type = "Toggle<RestConfig & { webhooks?: Toggle<WebhookOptions> }>")]
    pub rest: Option<Toggle<RestCallbacks>>,

    #[tsify(type = "Telemetry | undefined")]
    pub telemetry: Option<Telemetry>,
}

/// Extra details `onError` gets about an error.
#[derive(Serialize, tsify::Tsify)]
#[serde(rename_all = "camelCase")]
pub struct ErrorInfo {
    /// The OpenTelemetry trace id of the failed operation, when `otel` is on.
    #[tsify(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<String>,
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
    /// Starts a span and returns it. The other callbacks, and the start of a
    /// child, get back what it returned.
    #[tsify(type = "(parent: any, name: string, attributes: Record<string, any>) => any")]
    pub start: Js<Function>,

    #[tsify(type = "(span: any, attributes: Record<string, any>) => void")]
    pub set: Js<Function>,

    #[tsify(type = "(span: any, error: string | null) => void")]
    pub end: Js<Function>,

    /// The trace of a running span, for error reports.
    #[tsify(type = "(span: any) => string | undefined")]
    pub trace_id: Js<Function>,

    pub include_document: bool,
    pub include_variables: bool,
}

impl JsOptions {
    /// Returns the pubsub, for closing it.
    pub fn apply(self, mut data: rumble::Options, b: &mut Builder) -> Option<Arc<pubsub::JsPubSub>> {
        let api_docs = *data.api_docs.get_or_insert_with(in_development);
        b.configure(data);

        if let Some(webhooks) = self.rest.and_then(Toggle::options).and_then(|r| r.webhooks).and_then(Toggle::options)
            && let Some(rest) = &mut b.http.rest
        {
            rest.webhooks = Some(webhooks.config());
        }

        b.sleep = Some(Arc::new(host::sleep));
        // shared query subscriptions run as background tasks of the runtime
        b.spawn = Some(Arc::new(runtime::spawn_detached));
        let report = report(self.on_error);
        b.schema.errors.report = Some(report.clone());
        b.on_mcp_call = self.on_mcp_call.map(on_mcp_call);
        b.ai_detect = self.is_ai.map(|f| is_ai(f, report));
        b.ui_assets = UI_ASSETS.with_borrow(Clone::clone).filter(|_| api_docs).map(read_ui_asset);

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

impl WebhookOptions {
    fn config(self) -> rumble::WebhookConfig {
        rumble::WebhookConfig {
            send: match self.send {
                Some(send) => custom_send(send),
                None => Arc::new(|url, body| boxed(host::post_json(url, body))),
            },
            spawn: Arc::new(runtime::spawn_detached),
            sleep: Arc::new(host::sleep),
            new_id: Arc::new(rumble::random_id),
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

type Deliver = Arc<dyn Fn(String, serde_json::Value) -> BoxFuture<Result<(), rumble::Error>> + Send + Sync>;

fn custom_send(f: Js<Function>) -> Deliver {
    Arc::new(move |url, body| {
        let f = f.clone();

        boxed(async move {
            let body = json_to_js(&body).map_err(|e| rumble::Error::new(format!("{e:?}")))?;

            call_js(&f, &Array::of2(&JsValue::from_str(&url), &body))
                .await
                .map(|_| ())
                .map_err(|e| rumble::Error::new(format!("{e:?}")))
        })
    })
}

type Report = Arc<dyn Fn(&rumble::Error) + Send + Sync>;

/// Reports errors to `on_error`, or logs them.
fn report(on_error: Option<Js<Function>>) -> Report {
    Arc::new(move |e| {
        // reports run inside the operation's span
        let trace_id = tracing_js::current_trace_id();

        let Some(f) = &on_error else {
            let args = Array::of2(&"rumble:".into(), &e.message().into());
            if let Some(id) = trace_id {
                args.push(&format!("(trace {id})").into());
            }

            return host::console_error(&args);
        };

        let info = to_js(&ErrorInfo { trace_id });
        let _ = f.call2(&JsValue::NULL, &JsValue::from_str(e.message()), &info);
    })
}

fn on_mcp_call(f: Js<Function>) -> rumble::McpCallHook {
    Arc::new(move |call: rumble::McpCall, ctx: &rumble::Ctx| {
        let _ = f.call2(&JsValue::NULL, &to_js(&call), &ctx_js(ctx));
    })
}

fn to_js(value: &impl Serialize) -> JsValue {
    serde_json::to_value(value).ok().and_then(|v| json_to_js(&v).ok()).unwrap_or(JsValue::NULL)
}

/// A caller counts as an AI when `isAI` throws, so an error in it never shows
/// what is hidden from AI.
fn is_ai(f: Js<Function>, report: Report) -> rumble::AiDetect {
    Arc::new(move |ctx: &rumble::Ctx| match f.call1(&JsValue::NULL, &ctx_js(ctx)) {
        Ok(answer) => answer.is_truthy(),
        Err(e) => {
            report(&js_error(e));
            true
        }
    })
}

thread_local! {
    static UI_ASSETS: RefCell<Option<Js<Function>>> = const { RefCell::new(None) };
}

/// Sets where every engine gets the files of GraphiQL and the API reference
/// from: `read(name)` resolves to one (gzipped) or `undefined`. Runtimes
/// without package files leave it out and don't serve those pages.
#[wasm_bindgen(js_name = provideUiAssets)]
pub fn provide_ui_assets(
    #[wasm_bindgen(unchecked_param_type = "(name: string) => Promise<Uint8Array | undefined>")] read: Function,
) {
    UI_ASSETS.set(Some(Js(SendWrapper::new(read))));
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
