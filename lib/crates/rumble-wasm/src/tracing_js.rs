//! Forwards the engine's `tracing` spans to the JS telemetry hooks of the
//! engine that made them. One global subscriber serves every engine of the
//! module: a span names its engine through `rumble.instance` (root spans) or
//! inherits it from its parent. A span starts on the JS side when it is
//! first entered (or gets a child, or ends), so the hooks see the
//! attributes recorded right after creation, and its name (`otel.name`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Once, OnceLock};

use js_sys::{Function, Object, Reflect};
use send_wrapper::SendWrapper;
use serde_json::Value as Json;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::{LookupSpan, SpanRef};
use wasm_bindgen::JsValue;

/// `start(parent, name, attributes) => id`, `set(id, attributes)`,
/// `end(id, error)` and `traceId(id)`.
pub struct Hooks {
    pub start: SendWrapper<Function>,
    pub set: SendWrapper<Function>,
    pub end: SendWrapper<Function>,
    pub trace_id: Option<SendWrapper<Function>>,
}

fn engines() -> &'static Mutex<HashMap<String, Arc<Hooks>>> {
    static ENGINES: OnceLock<Mutex<HashMap<String, Arc<Hooks>>>> = OnceLock::new();
    ENGINES.get_or_init(Default::default)
}

/// Sends the spans of the engine `instance` to `hooks`.
pub fn register(instance: &str, hooks: Hooks) {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let layer = JsLayer.with_filter(tracing_subscriber::filter::filter_fn(|m| {
            m.is_span() && m.target().starts_with("rumble") && *m.level() <= tracing::Level::INFO
        }));

        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer));
    });

    engines().lock().unwrap().insert(instance.to_owned(), Arc::new(hooks));
}

pub fn unregister(instance: &str) {
    engines().lock().unwrap().remove(instance);
}

/// The trace of the span current now, from the hooks.
pub fn current_trace_id() -> Option<String> {
    let id = tracing::Span::current().id()?;

    tracing::dispatcher::get_default(|d| {
        let registry = d.downcast_ref::<tracing_subscriber::Registry>()?;
        let span = registry.span(&id)?;
        let (hooks, id) = started(&span)?;
        hooks.trace_id.as_ref()?.call1(&JsValue::NULL, &JsValue::from_f64(id)).ok()?.as_string()
    })
}

enum Route {
    Pending { hooks: Arc<Hooks>, parent: Option<f64>, name: String, attrs: Attrs },
    Started { hooks: Arc<Hooks>, id: f64, error: Option<String> },
}

/// A span's attributes before it starts.
#[derive(Default)]
struct Attrs {
    attrs: Vec<(String, Json)>,
    name: Option<String>,
    instance: Option<String>,
    error: Option<String>,
}

impl Visit for Attrs {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field.name(), Json::from(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field.name(), Json::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field.name(), Json::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.put(field.name(), Json::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field.name(), Json::from(value));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.put(field.name(), Json::from(format!("{value:?}")));
    }
}

impl Attrs {
    fn put(&mut self, name: &str, value: Json) {
        let text = || value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string());
        match name {
            "otel.name" => self.name = Some(text()),
            "otel.status_message" => self.error = Some(text()),
            "otel.status_code" | "otel.kind" => {}
            "rumble.instance" => self.instance = Some(text()),
            // one attribute per variable, as OpenTelemetry's GraphQL spans have them
            "graphql.variables" => {
                let vars = value.as_str().and_then(|v| serde_json::from_str::<Json>(v).ok());
                if let Some(Json::Object(vars)) = vars {
                    for (k, v) in vars {
                        let v = match v {
                            v @ (Json::String(_) | Json::Bool(_) | Json::Number(_)) => v,
                            other => Json::from(other.to_string()),
                        };

                        self.attrs.push((format!("graphql.variables.{k}"), v));
                    }
                }
            }
            _ => self.attrs.push((name.to_owned(), value)),
        }
    }

    fn js(&mut self) -> JsValue {
        let out = Object::new();
        for (k, v) in self.attrs.drain(..) {
            let v = match v {
                Json::String(s) => JsValue::from_str(&s),
                Json::Bool(b) => JsValue::from_bool(b),
                Json::Number(n) => JsValue::from_f64(n.as_f64().unwrap_or_default()),
                other => JsValue::from_str(&other.to_string()),
            };

            let _ = Reflect::set(&out, &JsValue::from_str(&k), &v);
        }

        out.into()
    }
}

/// Lives in the span's extensions, which must be `Send`: wasm has one thread.
struct Slot(SendWrapper<Route>);

/// Starts the span on the JS side if it has not yet; its hooks and JS id.
fn started<S: for<'a> LookupSpan<'a>>(span: &SpanRef<'_, S>) -> Option<(Arc<Hooks>, f64)> {
    let mut ext = span.extensions_mut();
    let slot = ext.get_mut::<Slot>()?;
    if let Route::Pending { hooks, parent, name, attrs } = &mut *slot.0 {
        let parent = parent.map(JsValue::from_f64).unwrap_or(JsValue::NULL);
        let id = hooks
            .start
            .call3(&JsValue::NULL, &parent, &JsValue::from_str(name), &attrs.js())
            .ok()
            .and_then(|id| id.as_f64())
            .unwrap_or_default();

        *slot.0 = Route::Started { hooks: hooks.clone(), id, error: attrs.error.take() };
    }

    match &*slot.0 {
        Route::Started { hooks, id, .. } => Some((hooks.clone(), *id)),
        Route::Pending { .. } => None,
    }
}

struct JsLayer;

impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> Layer<S> for JsLayer {
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut attrs = Attrs::default();
        attributes.record(&mut attrs);

        let parent = span.scope().skip(1).find_map(|p| started(&p));
        let (hooks, parent) = match parent {
            Some((hooks, id)) => (hooks, Some(id)),
            None => {
                let instance = attrs.instance.as_deref();
                let Some(hooks) = instance.and_then(|i| engines().lock().unwrap().get(i).cloned()) else { return };
                (hooks, None)
            }
        };

        let name = attrs.name.clone().unwrap_or_else(|| span.name().to_owned());
        span.extensions_mut().insert(Slot(SendWrapper::new(Route::Pending { hooks, parent, name, attrs })));
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut ext = span.extensions_mut();
        let Some(slot) = ext.get_mut::<Slot>() else { return };
        match &mut *slot.0 {
            Route::Pending { name, attrs, .. } => {
                values.record(attrs);

                if let Some(n) = attrs.name.take() {
                    *name = n;
                }
            }
            Route::Started { hooks, id, error } => {
                let mut attrs = Attrs::default();
                values.record(&mut attrs);

                if attrs.error.is_some() {
                    *error = attrs.error.take();
                }

                if !attrs.attrs.is_empty() {
                    let _ = hooks.set.call2(&JsValue::NULL, &JsValue::from_f64(*id), &attrs.js());
                }
            }
        }
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            started(&span);
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        started(&span);

        let mut ext = span.extensions_mut();
        if let Some(Slot(route)) = ext.remove::<Slot>()
            && let Route::Started { hooks, id, error } = route.take()
        {
            let error = error.as_deref().map(JsValue::from_str).unwrap_or(JsValue::NULL);
            let _ = hooks.end.call2(&JsValue::NULL, &JsValue::from_f64(id), &error);
        }
    }
}
