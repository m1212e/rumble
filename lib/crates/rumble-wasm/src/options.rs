//! The options of `rumble()` that aren't plain data: callbacks and host
//! functions. Their TypeScript types are generated from these structs. The
//! plain data is in [`data`].

mod data;
pub(crate) mod known;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use js_sys::{Array, Function, Object, Reflect, Uint8Array};
use rumble_core::change_feed::ChangeFeed;
use rumble_core::{
    AiDetect, Builder, Cors, Error, ErrorReport, Limits, McpCallHook, McpConfig, RestConfig, Search, SharedReads,
    Termination, Warn, WebhookConfig, ui, webhook,
};
use serde::{Deserialize, Serialize};
use tsify::Tsify;
use wasm_bindgen::prelude::*;

use crate::call::{boxed, call_js, ctx_js, notify};
use crate::columns::DrizzleColumn;
use crate::convert::{js_to_json, to_js};
use crate::errors::{err, error_text, js_error, setup_error, thrown};
use crate::js::{self, Js};
use crate::tracing_js::{self, LoggerOptions, OtelApi, OtelOptions, Sink};
use crate::{host, pubsub};

use data::duration;
pub use data::*;

/// What the engine reads from the options of `rumble()` besides the data: the
/// callbacks, and what the TS package adds. The latter is required (if need be
/// as `undefined`).
#[derive(Deserialize, Tsify)]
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

    /// Traces operations with OpenTelemetry. Needs `@opentelemetry/api`.
    ///
    /// @example
    /// ```ts
    /// otel: { tracer: trace.getTracer("api") },
    /// ```
    #[tsify(optional)]
    pub otel: Option<OtelOptions>,

    /// Logs every operation through your logger.
    ///
    /// @example
    /// ```ts
    /// logger: { logger: pino() },
    /// ```
    #[tsify(optional)]
    pub logger: Option<LoggerOptions>,

    /// The module `@opentelemetry/api`, when `otel` is on.
    #[tsify(type = "object | undefined")]
    pub otel_api: Option<Js<OtelApi>>,

    /// The Drizzle columns of each table.
    #[tsify(type = "Record<string, DrizzleColumn[]>")]
    pub columns: HashMap<String, Vec<DrizzleColumn>>,
}

/// Extra details `onError` gets about an error.
#[derive(Serialize, Tsify)]
#[serde(rename_all = "camelCase")]
pub struct ErrorInfo {
    /// The OpenTelemetry trace id of the failed operation, when `otel` is on.
    #[tsify(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<String>,

    /// The field that failed, e.g. `users.posts`.
    #[tsify(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,

    /// What your code threw, with its stack. Left out when rumble or the
    /// database failed.
    #[tsify(optional, type = "unknown")]
    #[serde(skip_serializing_if = "JsValue::is_undefined", with = "serde_wasm_bindgen::preserve")]
    error: JsValue,
}

/// The part of the REST options that holds callbacks.
#[derive(Default, Deserialize)]
pub struct RestCallbacks {
    webhooks: Option<Toggle<WebhookOptions>>,
}

/// Configures webhook subscriptions (`rest: { webhooks: { ... } }`).
#[derive(Default, Deserialize, Tsify)]
#[serde(rename_all = "camelCase")]
pub struct WebhookOptions {
    /// Ends each webhook subscription after this many seconds.
    #[tsify(optional, type = "number")]
    pub max_subscription_webhook_lifetime_seconds: Option<f64>,

    /// How many webhook subscriptions may run at once, for all callers
    /// together. More are refused with status 429.
    ///
    /// @default 1000
    #[tsify(optional, type = "number")]
    pub max_active: Option<f64>,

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
    /// The URL comes from the caller: whoever may subscribe can make the server
    /// `POST` to any http(s) address. Refuse the ones that only this server
    /// should reach (`localhost`, private networks) here.
    ///
    /// @default a JSON `POST` with `fetch`, which follows no redirects and ends
    /// after 30 seconds
    #[tsify(optional, type = "(url: string, body: unknown) => Promise<void>")]
    pub send: Option<Js<Function>>,
}

/// How `implementObject` exposes a table.
#[derive(Deserialize, Tsify)]
#[serde(rename_all = "camelCase")]
pub struct ObjectOptions {
    pub table: String,

    /// Names the GraphQL type, e.g. `"Author"`.
    ///
    /// @default the singular of the table name, e.g. `"Person"` for `people`
    #[tsify(optional)]
    pub ref_name: Option<String>,

    /// Adds your own fields. `parent` in `resolve` is the row.
    ///
    /// @example
    /// ```ts
    /// fields: (t) => ({
    ///   name: t.field({ type: "String", resolve: ({ parent: u }) => u.name }),
    /// }),
    /// ```
    #[tsify(optional, type = "unknown")]
    pub fields: Option<Js<JsValue>>,

    /// Picks the columns fuzzy `search` looks at, or turns it off with `false`.
    ///
    /// @default all text columns
    #[tsify(optional, type = "false | { columns: readonly string[] }")]
    pub search: Option<Js<JsValue>>,
}

/// The queries `implementQuery` adds for a table.
#[derive(Deserialize, Tsify)]
#[serde(rename_all = "camelCase")]
pub struct QueryOptions {
    pub table: String,

    /// Renames the list query.
    #[tsify(optional)]
    pub list_name: Option<String>,

    /// Renames the by-id query.
    #[tsify(optional)]
    pub single_name: Option<String>,

    /// The ability action the list query checks.
    ///
    /// @default "read"
    #[tsify(optional)]
    pub list_action: Option<String>,

    /// The ability action the by-id query checks.
    ///
    /// @default "read"
    #[tsify(optional)]
    pub read_action: Option<String>,
}

/// The count query `implementCount` adds for a table.
#[derive(Deserialize, Tsify)]
#[serde(rename_all = "camelCase")]
pub struct CountOptions {
    pub table: String,

    /// Renames the query.
    #[tsify(optional)]
    pub name: Option<String>,

    /// Decides per request whether the caller may count at all. Needed for
    /// tables with an app level filter, as counts include the rows it drops.
    #[tsify(optional, type = "(params: { context: any; isAI: boolean }) => boolean | Promise<boolean>")]
    pub is_allowed: Option<Js<Function>>,

    /// The ability action whose rows are counted.
    ///
    /// @default "read"
    #[tsify(optional)]
    pub list_action: Option<String>,
}

/// What of the options the setup keeps.
#[derive(Clone)]
pub struct Kept {
    /// To close it with the engine.
    pub pubsub: Option<Arc<pubsub::JsPubSub>>,

    /// Where the spans of the engine go once it is built.
    pub sink: Option<Arc<Sink>>,
}

impl JsOptions {
    pub fn apply(self, data: Options, b: &mut Builder) -> Kept {
        let api_docs = data.api_docs == Some(true);
        data.apply(b);

        if let Some(webhooks) = self.rest.and_then(Toggle::options).and_then(|r| r.webhooks).and_then(Toggle::options)
            && let Some(rest) = &mut b.http.rest
        {
            rest.webhooks = Some(webhooks.config());
        }

        let report = report(self.on_error.clone());
        b.schema.errors.report = Some(report.clone());
        b.on_mcp_call = self.on_mcp_call.map(on_mcp_call);
        b.ai_detect = self.is_ai.map(|f| is_ai(f, report));
        b.ui_assets = UI_ASSETS.with_borrow(Clone::clone).filter(|_| api_docs).map(read_ui_asset);

        let sink = Sink::new(self.otel_api, self.otel, self.logger, self.on_error).map(Arc::new);
        if let Some(sink) = &sink {
            b.telemetry = sink.config();
        }

        b.warn = warn(sink.clone());

        let pubsub = self.pubsub.map(|p| Arc::new(pubsub::JsPubSub::new(p)));
        b.pubsub = pubsub.clone().map(|p| p as Arc<dyn rumble_core::pubsub::PubSubBackend>);
        Kept { pubsub, sink }
    }
}

/// Whether options that the app leaves out are those of a developer's machine.
pub(crate) fn in_development() -> bool {
    js::env("NODE_ENV").as_deref() == Some("development")
}

/// The options that are data. Those that are `undefined` mean the default at
/// every level, while `null` lifts a limit.
pub fn read_data(options: &JsValue) -> Result<Options, JsValue> {
    check_options(options)?;
    let mut data = serde_json::Map::new();
    for name in known::fields_of::<Options>() {
        let value = Reflect::get(options, &JsValue::from_str(name))?;
        if !value.is_undefined() {
            data.insert((*name).into(), option_json(name, &value)?);
        }
    }

    if in_development() {
        data::add_development_defaults(&mut data);
    }

    serde_json::from_value(data.into()).map_err(err)
}

/// The option `name` as JSON. One of the wrong type is refused here, where its
/// name is known.
fn option_json(name: &str, value: &JsValue) -> Result<serde_json::Value, JsValue> {
    let json = js_to_json(value)?;
    let option = serde_json::json!({ name: &json });
    match serde_json::from_value::<Options>(option) {
        Ok(_) => Ok(json),
        Err(e) => Err(setup_error(format!("the option `{name}`: {e}"))),
    }
}

/// What `lib/ts` adds to the options for the engine. Apps don't set these.
const FROM_TS: [&str; 2] = ["otelApi", "columns"];

/// Refuses options rumble doesn't know, at every level.
fn check_options(options: &JsValue) -> Result<(), JsValue> {
    let from_app = Object::assign(&Object::new(), options.unchecked_ref());
    for name in FROM_TS {
        Reflect::delete_property(&from_app, &name.into())?;
    }

    let callbacks = known::fields_of::<JsOptions>().iter().filter(|name| !FROM_TS.contains(name));
    let known = known::fields_of::<Options>().iter().chain(callbacks).chain(&["db", "context", "actions"]);
    known::check_names(&from_app, "rumble()", &known.copied().collect::<Vec<_>>())?;

    let rest = js::get(options, "rest")?;
    let of = |name: &str| js::get(options, name);
    known::check::<RestConfig>(&rest, "`rest`", &["webhooks"])?;
    known::check::<WebhookOptions>(&js::get(&rest, "webhooks")?, "`rest.webhooks`", &[])?;
    known::check::<Search>(&of("search")?, "`search`", &[])?;
    known::check::<Limits>(&of("limits")?, "`limits`", &[])?;
    known::check::<SharedReads>(&of("sharedReads")?, "`sharedReads`", &[])?;
    known::check::<Cors>(&of("cors")?, "`cors`", &[])?;
    known::check::<McpConfig>(&of("mcp")?, "`mcp`", &[])?;
    known::check::<ChangeFeed>(&of("changeFeed")?, "`changeFeed`", &[])?;
    known::check::<OtelOptions>(&of("otel")?, "`otel`", &[])?;
    known::check::<LoggerOptions>(&of("logger")?, "`logger`", &[])
}

impl WebhookOptions {
    fn config(self) -> WebhookConfig {
        WebhookConfig {
            deliver: match self.send {
                Some(send) => custom_send(send),
                None => Arc::new(|url, body| boxed(host::post_json(url, body))),
            },
            max_active: Some(self.max_active.map_or(webhook::DEFAULT_MAX_ACTIVE, |count| count as usize)),
            max_lifetime: self.max_subscription_webhook_lifetime_seconds.and_then(duration),
            termination: self.termination_message.and_then(termination_message),
        }
    }
}

fn termination_message(value: Js<JsValue>) -> Option<Termination> {
    if let Some(f) = value.dyn_ref::<Function>() {
        let f = Js::new(f.clone());

        return Some(Termination::Custom(Arc::new(move |reason: &str| {
            let message = f.call1(&JsValue::NULL, &reason.into()).and_then(|message| js_to_json(&message));

            // the webhook still has to hear that its subscription ended
            message.unwrap_or_else(|e| {
                log(&Error::internal(format!("`terminationMessage` failed: {}", error_text(&e))), None);
                serde_json::json!({ "reason": reason })
            })
        })));
    }

    if let Some(text) = value.as_string() {
        return Some(Termination::Text(text));
    }

    value.is_truthy().then_some(Termination::Reason)
}

fn custom_send(f: Js<Function>) -> webhook::Deliver {
    Arc::new(move |url, body| {
        let f = f.clone();

        boxed(async move {
            let body = to_js(&body).map_err(js_error)?;
            call_js(&f, &Array::of2(&url.into(), &body)).await.map(drop).map_err(js_error)
        })
    })
}

/// Reports errors to `on_error`, or logs them.
fn report(on_error: Option<Js<Function>>) -> ErrorReport {
    // reports run inside the operation's span
    Arc::new(move |e| report_error(on_error.as_ref(), e, tracing_js::current_trace_id()))
}

pub(crate) fn report_error(on_error: Option<&Js<Function>>, e: &Error, trace_id: Option<String>) {
    let Some(f) = on_error else { return log(e, trace_id) };
    let message = e.message();
    let info = ErrorInfo { trace_id, path: e.path().map(Into::into), error: thrown(e).unwrap_or_default() };
    // field by field, as JSON would lose the error
    let info = serde_wasm_bindgen::to_value(&info).unwrap_or_default();
    notify(f, &Array::of2(&message.into(), &info), format!("`onError` for \"{message}\""));
}

/// Writes warnings to the app's logger, or else to the console.
fn warn(sink: Option<Arc<Sink>>) -> Warn {
    Arc::new(move |message| {
        if !sink.as_ref().is_some_and(|sink| sink.warn(message)) {
            web_sys::console::warn_2(&"rumble:".into(), &message.into());
        }
    })
}

/// Writes an error to the console: the field that failed, and what the app's
/// code threw, as the console shows its stack.
fn log(e: &Error, trace_id: Option<String>) {
    let args = Array::of1(&"rumble:".into());
    if let Some(field) = e.path() {
        args.push(&format!("`{field}` failed:").into());
    }

    // our own messages say it all, the stack of those is in the engine
    let is_ours = e.message().starts_with("rumble: ");
    let thrown = thrown(e).filter(|_| !is_ours);
    args.push(&thrown.unwrap_or_else(|| e.message().trim_start_matches("rumble: ").into()));
    if let Some(id) = trace_id {
        args.push(&format!("(trace {id})").into());
    }

    web_sys::console::error(&args);
}

fn on_mcp_call(f: Js<Function>) -> McpCallHook {
    Arc::new(move |call: rumble_core::McpCall, ctx: &rumble_core::Ctx| {
        let what = format!("`onMcpCall` for \"{}\"", call.tool);
        let call = to_js(&McpCall::from(call)).unwrap_or_default();
        notify(&f, &Array::of2(&call, &ctx_js(ctx)), what);
    })
}

/// A caller counts as an AI when `isAI` throws, so an error in it never shows
/// what is hidden from AI.
fn is_ai(f: Js<Function>, report: ErrorReport) -> AiDetect {
    Arc::new(move |ctx: &rumble_core::Ctx| match f.call1(&JsValue::NULL, &ctx_js(ctx)) {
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
/// from: `read(name)` resolves to one, gzipped, or rejects if it is missing.
/// Runtimes without package files leave it out and don't serve those pages.
#[wasm_bindgen(js_name = provideUiAssets)]
pub fn provide_ui_assets(
    #[wasm_bindgen(unchecked_param_type = "(name: string) => Promise<Uint8Array>")] read: Function,
) {
    UI_ASSETS.set(Some(Js::new(read)));
}

fn read_ui_asset(f: Js<Function>) -> ui::Assets {
    Arc::new(move |name| {
        let f = f.clone();

        boxed(async move {
            let file = call_js(&f, &Array::of1(&JsValue::from_str(&name))).await.ok()?;
            file.dyn_into::<Uint8Array>().ok().map(|a| a.to_vec())
        })
    })
}
