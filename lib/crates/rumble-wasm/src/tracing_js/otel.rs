//! What rumble uses of `@opentelemetry/api`.

use wasm_bindgen::prelude::*;

use crate::convert::js_to_text;
use crate::host;

/// `SpanStatusCode.ERROR`
pub(super) const STATUS_ERROR: u32 = 2;

#[wasm_bindgen]
extern "C" {
    /// The module `@opentelemetry/api`.
    #[wasm_bindgen(is_type_of = JsValue::is_object)]
    pub type OtelApi;

    #[wasm_bindgen(method, getter)]
    pub(super) fn context(this: &OtelApi) -> ContextApi;

    #[wasm_bindgen(method, getter)]
    pub(super) fn trace(this: &OtelApi) -> TraceApi;

    #[wasm_bindgen(method, js_name = isSpanContextValid)]
    pub(super) fn is_span_context_valid(this: &OtelApi, context: &SpanContext) -> bool;

    pub(super) type ContextApi;

    #[wasm_bindgen(method)]
    pub(super) fn active(this: &ContextApi) -> JsValue;

    pub(super) type TraceApi;

    #[wasm_bindgen(method, js_name = getTracer)]
    pub(super) fn get_tracer(this: &TraceApi, name: &str) -> Tracer;

    #[wasm_bindgen(method, js_name = setSpan)]
    pub(super) fn set_span(this: &TraceApi, context: &JsValue, span: &OtelSpan) -> JsValue;

    #[wasm_bindgen(is_type_of = JsValue::is_object)]
    pub type Tracer;

    #[wasm_bindgen(method, catch, js_name = startSpan)]
    pub(super) fn start_span(
        this: &Tracer,
        name: &str,
        options: &JsValue,
        context: &JsValue,
    ) -> Result<OtelSpan, JsValue>;

    #[derive(Clone)]
    pub(super) type OtelSpan;

    #[wasm_bindgen(method, catch, js_name = setAttributes)]
    pub(super) fn set_attributes(this: &OtelSpan, attributes: &JsValue) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch, js_name = recordException)]
    pub(super) fn record_exception(this: &OtelSpan, exception: &JsValue) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch, js_name = setStatus)]
    pub(super) fn set_status(this: &OtelSpan, status: &JsValue) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch)]
    pub(super) fn end(this: &OtelSpan) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch, js_name = spanContext)]
    pub(super) fn span_context(this: &OtelSpan) -> Result<Option<SpanContext>, JsValue>;

    pub(super) type SpanContext;

    #[wasm_bindgen(method, getter, js_name = traceId)]
    pub(super) fn trace_id(this: &SpanContext) -> JsValue;

    #[wasm_bindgen(method, getter, js_name = spanId)]
    pub(super) fn span_id(this: &SpanContext) -> JsValue;

    #[wasm_bindgen(method, getter, js_name = traceFlags)]
    pub(super) fn trace_flags(this: &SpanContext) -> JsValue;
}

/// A variable as a span attribute, which can't be an object or a bigint.
pub(super) fn attribute(value: &JsValue) -> JsValue {
    if value.is_bigint() {
        return host::js_text(value).unwrap_or_default().into();
    }

    if !value.is_object() {
        return value.clone();
    }

    // not JSON either, e.g. circular
    js_to_text(value).or_else(|_| host::js_text(value)).unwrap_or_default().into()
}
