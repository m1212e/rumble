//! The engine-wide options from JS, as one object: data and callbacks. Its
//! TypeScript type is generated from these structs; callbacks are required
//! there (if need be as `undefined`), so forgetting one is a type error.

use std::time::Duration;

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

/// The engine-wide options.
#[derive(Deserialize, tsify::Tsify)]
#[serde(rename_all = "camelCase")]
pub struct EngineOptions {
    /// The options that are data. Other fields in here are ignored.
    pub data: rumble::Options,

    /// Resolves after `ms`: the timer for subscription lifetimes, debouncing
    /// and keep-alives.
    #[tsify(type = "(ms: number) => Promise<void>")]
    pub sleep: Js<Function>,

    /// Sees every internal error.
    #[tsify(type = "(message: string, info: { traceId?: string }) => void")]
    pub on_error: Js<Function>,

    /// Sees every MCP tool call.
    #[tsify(type = "((call: any, context: any) => void) | undefined")]
    pub on_mcp_call: Option<Js<Function>>,

    /// Sees every change this instance makes, to share it with other
    /// instances through a broker.
    #[tsify(type = "((change: string) => void) | undefined")]
    pub on_change: Option<Js<Function>>,

    /// Tells AI callers apart; requests over MCP always are.
    #[serde(rename = "isAI")]
    #[tsify(type = "((context: any) => boolean) | undefined")]
    pub is_ai: Option<Js<Function>>,

    /// Resolves to a UI file (gzipped bytes) or `undefined`: GraphiQL and the
    /// API reference, served with the API docs.
    #[tsify(type = "((name: string) => Promise<Uint8Array | undefined>) | undefined")]
    pub read_ui_asset: Option<Js<Function>>,

    #[tsify(type = "Telemetry | undefined")]
    pub telemetry: Option<Telemetry>,

    #[tsify(type = "Webhooks | undefined")]
    pub webhooks: Option<Webhooks>,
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

/// Delivers subscriptions to webhooks under the REST base path.
#[derive(Deserialize, tsify::Tsify)]
#[serde(rename_all = "camelCase")]
pub struct Webhooks {
    /// POSTs `body` as JSON, rejects on failure.
    #[tsify(type = "(url: string, body: unknown) => Promise<void>")]
    pub send: Js<Function>,

    /// Makes the id of a new subscription.
    #[tsify(type = "() => string")]
    pub new_id: Js<Function>,

    #[tsify(type = "number | undefined")]
    pub max_lifetime_seconds: Option<f64>,

    /// The last message: none, the reason, a text, or built from the reason.
    #[tsify(type = "boolean | string | ((reason: string) => unknown) | undefined")]
    pub termination: Option<Js<JsValue>>,
}

impl EngineOptions {
    pub fn apply(self, b: &mut Builder) -> Result<(), rumble::Error> {
        let sleep = sleep(self.sleep);
        b.configure(self.data);

        if let Some(webhooks) = self.webhooks {
            let rest = b.http.rest.as_mut().ok_or_else(|| rumble::Error::new("webhooks need the REST API"))?;
            rest.webhooks = Some(webhooks.config(sleep.clone()));
        }

        b.sleep = Some(sleep);
        // shared query subscriptions run as background tasks of the runtime
        b.spawn = Some(Arc::new(runtime::spawn_detached));
        b.schema.errors.report = Some(report(self.on_error));
        b.on_mcp_call = self.on_mcp_call.map(on_mcp_call);
        b.on_change = self.on_change.map(on_change);
        b.ai_detect = self.is_ai.map(is_ai);
        b.ui_assets = self.read_ui_asset.map(read_ui_asset);

        if let Some(telemetry) = self.telemetry {
            b.telemetry.include_document = telemetry.include_document;
            b.telemetry.include_variables = telemetry.include_variables;
            tracing_js::register(&b.instance, telemetry);
        }

        Ok(())
    }
}

impl Webhooks {
    fn config(self, sleep: Sleep) -> rumble::WebhookConfig {
        let Webhooks { send, new_id, max_lifetime_seconds, termination } = self;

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
            new_id: Arc::new(move || new_id.call0(&JsValue::NULL).ok().and_then(|v| v.as_string()).unwrap_or_default()),
            max_lifetime: max_lifetime_seconds.map(|s| Duration::from_millis((s * 1000.0) as u64)),
            termination: termination.and_then(termination_message),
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

fn report(f: Js<Function>) -> Arc<dyn Fn(&rumble::Error) + Send + Sync> {
    Arc::new(move |e| {
        let info = js_sys::Object::new();
        // reports run inside the operation's span
        if let Some(id) = tracing_js::current_trace_id() {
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

fn on_change(f: Js<Function>) -> Arc<dyn Fn(&str) + Send + Sync> {
    Arc::new(move |change| {
        let _ = f.call1(&JsValue::NULL, &JsValue::from_str(change));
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
