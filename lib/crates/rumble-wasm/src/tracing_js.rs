//! Writes the engine's `tracing` spans to OpenTelemetry and to the logger of
//! the engine that made them. One global subscriber serves every engine of the
//! module: a span names its engine through `rumble.instance` (root spans) or
//! inherits it from its parent. A span starts on the JS side when it is
//! first entered (or gets a child, or ends), so it has the attributes recorded
//! right after creation, and its name (`otel.name`).
//!
//! The functions of the app that run here (tracer, logger, redactors) may call
//! rumble themselves, so no lock is held while they do.

use std::fmt::Debug;
use std::sync::{Arc, Mutex, Once, OnceLock};

use js_sys::{JSON, Object};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::{LookupSpan, SpanRef};

use super::*;

/// `SpanStatusCode.ERROR` of OpenTelemetry.
const STATUS_ERROR: u32 = 2;

#[wasm_bindgen(typescript_custom_section)]
const TYPES: &str = r#"
/**
 * A logger rumble writes one line per operation to. pino fits as is.
 */
export type RumbleLogger = {
    info(fields: Record<string, unknown>, message: string): void;
    error(fields: Record<string, unknown>, message: string): void;
};

/**
 * Records operation variables. Pass a function to redact them. If it throws,
 * the variables are left out and `onError` gets the error.
 *
 * @example
 * ```ts
 * const r = await rumble({
 *   db,
 *   logger: { logger, includeVariables: ({ password, ...rest }) => rest },
 * });
 * ```
 */
export type IncludeVariables =
    | boolean
    | ((variables: Record<string, unknown>) => Record<string, unknown> | undefined);
"#;

#[wasm_bindgen]
extern "C" {
    /// The module `@opentelemetry/api`.
    #[wasm_bindgen(is_type_of = JsValue::is_object)]
    pub type OtelApi;

    #[wasm_bindgen(method, getter)]
    fn context(this: &OtelApi) -> ContextApi;

    #[wasm_bindgen(method, getter)]
    fn trace(this: &OtelApi) -> TraceApi;

    #[wasm_bindgen(method, js_name = isSpanContextValid)]
    fn is_span_context_valid(this: &OtelApi, context: &SpanContext) -> bool;

    type ContextApi;

    #[wasm_bindgen(method)]
    fn active(this: &ContextApi) -> JsValue;

    type TraceApi;

    #[wasm_bindgen(method, js_name = getTracer)]
    fn get_tracer(this: &TraceApi, name: &str) -> Tracer;

    #[wasm_bindgen(method, js_name = setSpan)]
    fn set_span(this: &TraceApi, context: &JsValue, span: &OtelSpan) -> JsValue;

    #[wasm_bindgen(is_type_of = JsValue::is_object)]
    pub type Tracer;

    #[wasm_bindgen(method, catch, js_name = startSpan)]
    fn start_span(this: &Tracer, name: &str, options: &JsValue, context: &JsValue) -> Result<OtelSpan, JsValue>;

    #[derive(Clone)]
    type OtelSpan;

    #[wasm_bindgen(method, catch, js_name = setAttributes)]
    fn set_attributes(this: &OtelSpan, attributes: &JsValue) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch, js_name = recordException)]
    fn record_exception(this: &OtelSpan, exception: &JsValue) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch, js_name = setStatus)]
    fn set_status(this: &OtelSpan, status: &JsValue) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch)]
    fn end(this: &OtelSpan) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch, js_name = spanContext)]
    fn span_context(this: &OtelSpan) -> Result<Option<SpanContext>, JsValue>;

    type SpanContext;

    #[wasm_bindgen(method, getter, js_name = traceId)]
    fn trace_id(this: &SpanContext) -> JsValue;

    #[wasm_bindgen(method, getter, js_name = spanId)]
    fn span_id(this: &SpanContext) -> JsValue;

    #[wasm_bindgen(method, getter, js_name = traceFlags)]
    fn trace_flags(this: &SpanContext) -> JsValue;

    #[wasm_bindgen(is_type_of = JsValue::is_object)]
    pub type Logger;

    #[wasm_bindgen(method, catch)]
    fn info(this: &Logger, fields: &JsValue, message: &str) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch)]
    fn error(this: &Logger, fields: &JsValue, message: &str) -> Result<(), JsValue>;
}

/// Traces every operation with OpenTelemetry.
///
/// @example
/// ```ts
/// const r = await rumble({ db, otel: { tracer: trace.getTracer("api") } });
/// ```
#[derive(Deserialize, tsify::Tsify)]
#[serde(rename_all = "camelCase")]
pub struct OtelOptions {
    /// Turns tracing on or off without removing the options.
    ///
    /// @default true
    #[tsify(optional)]
    pub enabled: Option<bool>,

    /// The tracer to use. Leave it out to use the global tracer provider.
    #[tsify(optional, type = "import('@opentelemetry/api').Tracer")]
    pub tracer: Option<Js<Tracer>>,

    /// Adds the GraphQL document to each span. Turn it off if documents may
    /// hold user data.
    ///
    /// @default true
    #[tsify(optional)]
    pub include_document: Option<bool>,

    /// Adds the operation variables to each span. Pass a function to redact
    /// them.
    ///
    /// @default true
    #[tsify(optional, type = "IncludeVariables")]
    pub include_variables: Option<Js<JsValue>>,
}

/// Logs one line per finished operation.
///
/// @example
/// ```ts
/// const r = await rumble({ db, logger: { logger: pino() } });
/// ```
#[derive(Deserialize, tsify::Tsify)]
#[serde(rename_all = "camelCase")]
pub struct LoggerOptions {
    /// Turns logging on or off without removing the options.
    ///
    /// @default true
    #[tsify(optional)]
    pub enabled: Option<bool>,

    /// The logger to write to.
    #[tsify(type = "RumbleLogger")]
    pub logger: Js<Logger>,

    /// Adds the trace id to each line, so logs and traces link up. Needs `otel`.
    ///
    /// @default true
    #[tsify(optional)]
    pub inject_trace_id: Option<bool>,

    /// Adds the operation variables to each line. Pass a function to redact
    /// them.
    ///
    /// @default true
    #[tsify(optional, type = "IncludeVariables")]
    pub include_variables: Option<Js<JsValue>>,
}

/// Where the spans of an engine go.
pub struct Sink {
    otel: Option<Otel>,
    log: Option<Log>,
    on_error: Option<Js<Function>>,
}

struct Otel {
    api: Js<OtelApi>,
    tracer: Js<Tracer>,
    document: bool,
    variables: Variables,
}

struct Log {
    logger: Js<Logger>,
    trace_id: bool,
    variables: Variables,
}

/// Which variables of an operation a sink gets.
enum Variables {
    All,
    None,
    Redacted(Js<Function>),
}

impl Variables {
    fn new(include: Option<Js<JsValue>>) -> Self {
        let Some(include) = include else { return Self::All };
        if let Some(redact) = include.dyn_ref::<Function>() {
            return Self::Redacted(Js::new(redact.clone()));
        }

        if include.is_truthy() { Self::All } else { Self::None }
    }

    fn wanted(&self) -> bool {
        !matches!(self, Self::None)
    }

    /// The variables from their JSON text. Every sink reads its own, as a
    /// redactor may change them.
    fn read(&self, json: Option<&str>) -> Result<Vec<(String, JsValue)>, JsValue> {
        let Some(json) = json.filter(|_| self.wanted()) else { return Ok(vec![]) };
        let mut variables = JSON::parse(json)?;
        if let Self::Redacted(redact) = self {
            variables = redact.call1(&JsValue::UNDEFINED, &variables)?;
        }

        Ok(config::entries(&variables))
    }
}

impl Sink {
    /// Returns nothing when tracing and logging are off.
    pub fn new(
        api: Option<Js<OtelApi>>,
        otel: Option<OtelOptions>,
        logger: Option<LoggerOptions>,
        on_error: Option<Js<Function>>,
    ) -> Option<Self> {
        let otel = api.zip(otel.filter(|o| o.enabled.unwrap_or(true))).map(|(api, options)| Otel {
            tracer: options.tracer.unwrap_or_else(|| Js::new(api.trace().get_tracer("rumble"))),
            document: options.include_document.unwrap_or(true),
            variables: Variables::new(options.include_variables),
            api,
        });

        let log = logger.filter(|l| l.enabled.unwrap_or(true)).map(|options| Log {
            logger: options.logger,
            trace_id: options.inject_trace_id.unwrap_or(true),
            variables: Variables::new(options.include_variables),
        });

        (otel.is_some() || log.is_some()).then_some(Self { otel, log, on_error })
    }

    /// What the engine attaches to its operation spans for this sink.
    pub fn config(&self) -> rumble::TelemetryConfig {
        rumble::TelemetryConfig {
            include_document: self.otel.as_ref().is_some_and(|o| o.document),
            include_variables: self.otel.as_ref().is_some_and(|o| o.variables.wanted())
                || self.log.as_ref().is_some_and(|l| l.variables.wanted()),
            redact: None,
        }
    }

    /// Whether spans called `name` go anywhere: a log line is written per
    /// operation, the steps inside one only go to OpenTelemetry.
    fn wants(&self, name: &str) -> bool {
        self.otel.is_some() || is_operation(name)
    }
}

fn is_operation(span: &str) -> bool {
    matches!(span, "graphql.execute" | "graphql.subscribe")
}

fn sinks() -> &'static Mutex<HashMap<String, Arc<Sink>>> {
    static SINKS: OnceLock<Mutex<HashMap<String, Arc<Sink>>>> = OnceLock::new();
    SINKS.get_or_init(Default::default)
}

/// Sends the spans of the engine `instance` to `sink`.
pub fn register(instance: &str, sink: Sink) {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let layer = JsLayer.with_filter(tracing_subscriber::filter::filter_fn(|m| {
            m.is_span() && m.target().starts_with("rumble") && *m.level() <= tracing::Level::INFO
        }));

        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer));
    });

    sinks().lock().unwrap().insert(instance.to_owned(), Arc::new(sink));
}

pub fn unregister(instance: &str) {
    sinks().lock().unwrap().remove(instance);
}

/// The OpenTelemetry trace of the span current now.
pub fn current_trace_id() -> Option<String> {
    let id = tracing::Span::current().id()?;

    tracing::dispatcher::get_default(|d| {
        let registry = d.downcast_ref::<tracing_subscriber::Registry>()?;
        let (sink, span) = started(&registry.span(&id)?)?;
        trace_id(&sink, span.as_ref())
    })
}

fn trace_id(sink: &Sink, span: Option<&OtelSpan>) -> Option<String> {
    span_context(sink, span)?.trace_id().as_string()
}

/// The ids of a span, unless it is a no-op one (no OpenTelemetry SDK runs).
fn span_context(sink: &Sink, span: Option<&OtelSpan>) -> Option<SpanContext> {
    let context = span?.span_context().ok()??;
    sink.otel.as_ref()?.api.is_span_context_valid(&context).then_some(context)
}

/// What a span recorded.
#[derive(Default)]
struct Recorded {
    attributes: Vec<(&'static str, JsValue)>,
    name: Option<String>,
    instance: Option<String>,
    error: Option<String>,

    /// As JSON text.
    variables: Option<String>,
}

impl Visit for Recorded {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "otel.name" => self.name = Some(value.into()),
            "otel.status_message" => self.error = Some(value.into()),
            "otel.status_code" | "otel.kind" => {}
            "rumble.instance" => self.instance = Some(value.into()),
            "graphql.variables" => self.variables = Some(value.into()),
            name => self.attributes.push((name, value.into())),
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_f64(field, value as f64);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_f64(field, value as f64);
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.attributes.push((field.name(), value.into()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.attributes.push((field.name(), value.into()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.record_str(field, &format!("{value:?}"));
    }
}

/// A span of the engine, kept with it until it ends.
enum State {
    Waiting { sink: Arc<Sink>, parent: Option<OtelSpan>, name: String, recorded: Recorded },
    Running(Running),
}

struct Running {
    sink: Arc<Sink>,

    /// Not there when only logging is on.
    span: Option<OtelSpan>,

    recorded: Recorded,
    started: f64,
}

/// Lives in the span's extensions, which must be `Send`: wasm has one thread.
struct Slot(SendWrapper<State>);

impl Slot {
    fn new(state: State) -> Self {
        Self(SendWrapper::new(state))
    }
}

/// Starts the span on the JS side if it has not yet. Returns its sink and the
/// OpenTelemetry span.
fn started<S: for<'a> LookupSpan<'a>>(span: &SpanRef<'_, S>) -> Option<(Arc<Sink>, Option<OtelSpan>)> {
    let slot = span.extensions_mut().remove::<Slot>()?;
    let (running, failed) = match slot.0.take() {
        State::Waiting { sink, parent, name, recorded } => Running::start(sink, parent, &name, recorded),
        State::Running(running) => (running, None),
    };

    let (sink, otel) = (running.sink.clone(), running.span.clone());
    span.extensions_mut().replace(Slot::new(State::Running(running)));

    if let Some(e) = failed {
        report_variables(&sink, otel.as_ref(), e);
    }

    Some((sink, otel))
}

/// A redactor threw: its sink goes without variables.
fn report_variables(sink: &Sink, span: Option<&OtelSpan>, e: JsValue) {
    report_message(sink.on_error.as_ref(), js_error(e).message(), trace_id(sink, span));
}

impl Running {
    /// Starts the span, and returns what a redactor threw.
    fn start(sink: Arc<Sink>, parent: Option<OtelSpan>, name: &str, recorded: Recorded) -> (Self, Option<JsValue>) {
        let mut failed = None;

        let span = sink.otel.as_ref().and_then(|otel| {
            let attributes = object(&recorded.attributes);
            let variables = otel.variables.read(recorded.variables.as_deref()).unwrap_or_else(|e| {
                failed = Some(e);
                vec![]
            });

            // one attribute per variable, as OpenTelemetry's GraphQL spans have them
            for (name, value) in variables {
                if !value.is_null() && !value.is_undefined() {
                    set(&attributes, &format!("graphql.variables.{name}"), &attribute(&value));
                }
            }

            let mut context = otel.api.context().active();
            if let Some(parent) = parent {
                context = otel.api.trace().set_span(&context, &parent);
            }

            let options = object(&[("attributes", attributes.into())]);
            otel.tracer.start_span(name, &options, &context).ok()
        });

        (Self { sink, span, recorded, started: host::now() }, failed)
    }

    fn end(mut self, name: &str) {
        let error = self.recorded.error.take();

        if let Some(span) = &self.span {
            if let Some(message) = &error {
                let exception = object(&[("name", "GraphQLError".into()), ("message", message.into())]);
                let _ = span.record_exception(&exception);
                let _ = span.set_status(&object(&[("code", STATUS_ERROR.into()), ("message", message.into())]));
            }

            let _ = span.end();
        }

        if let Some(log) = self.sink.log.as_ref().filter(|_| is_operation(name)) {
            self.log(log, name, error);
        }
    }

    /// Logs a finished operation.
    fn log(&self, log: &Log, name: &str, error: Option<String>) {
        let duration = host::now() - self.started;
        let fields = Object::new();

        for (name, value) in self.recorded.attributes.iter().filter(|(name, _)| *name != "graphql.document") {
            set(&fields, name, value);
        }

        set(&fields, "durationMs", &duration.into());

        match log.variables.read(self.recorded.variables.as_deref()) {
            Ok(variables) if variables.is_empty() => {}
            Ok(variables) => set(&fields, "graphql.variables", &object(&variables)),
            Err(e) => report_variables(&self.sink, self.span.as_ref(), e),
        }

        if log.trace_id
            && let Some(context) = span_context(&self.sink, self.span.as_ref())
        {
            set(&fields, "trace_id", &context.trace_id());
            set(&fields, "span_id", &context.span_id());
            set(&fields, "trace_flags", &context.trace_flags());
        }

        let what = if name == "graphql.subscribe" { "subscription" } else { "execute" };
        let _ = match error {
            Some(message) => {
                set(&fields, "error", &message.into());
                log.logger.error(&fields, &format!("graphql {what} failed"))
            }
            None => log.logger.info(&fields, &format!("graphql {what} completed")),
        };
    }
}

fn object<K: AsRef<str>>(entries: &[(K, JsValue)]) -> Object {
    let object = Object::new();
    for (name, value) in entries {
        set(&object, name.as_ref(), value);
    }

    object
}

fn set(object: &Object, name: &str, value: &JsValue) {
    let _ = Reflect::set(object, &name.into(), value);
}

/// A variable as a span attribute, which can't be an object or a bigint.
fn attribute(value: &JsValue) -> JsValue {
    if value.is_bigint() {
        return host::js_text(value).unwrap_or_default().into();
    }

    if !value.is_object() {
        return value.clone();
    }

    JSON::stringify(value)
        .or_else(|_| stringify_bigints(value))
        .map(JsValue::from)
        // e.g. circular
        .unwrap_or_else(|_| host::js_text(value).unwrap_or_default().into())
}

struct JsLayer;

impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> Layer<S> for JsLayer {
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let parent = span.scope().skip(1).find_map(|p| started(&p));
        if parent.as_ref().is_some_and(|(sink, _)| !sink.wants(span.name())) {
            return;
        }

        let mut recorded = Recorded::default();
        attributes.record(&mut recorded);

        let (sink, parent) = match parent {
            Some(parent) => parent,
            None => {
                let instance = recorded.instance.as_deref();
                let Some(sink) = instance.and_then(|i| sinks().lock().unwrap().get(i).cloned()) else { return };
                (sink, None)
            }
        };

        if sink.wants(span.name()) {
            let name = recorded.name.take().unwrap_or_else(|| span.name().to_owned());
            span.extensions_mut().insert(Slot::new(State::Waiting { sink, parent, name, recorded }));
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };

        let (otel, attributes) = {
            let mut ext = span.extensions_mut();
            let Some(slot) = ext.get_mut::<Slot>() else { return };

            match &mut *slot.0 {
                State::Waiting { name, recorded, .. } => {
                    values.record(recorded);
                    if let Some(n) = recorded.name.take() {
                        *name = n;
                    }

                    return;
                }
                State::Running(running) => {
                    let before = running.recorded.attributes.len();
                    values.record(&mut running.recorded);
                    (running.span.clone(), running.recorded.attributes[before..].to_vec())
                }
            }
        };

        if let Some(otel) = otel.filter(|_| !attributes.is_empty()) {
            let _ = otel.set_attributes(&object(&attributes));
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

        let slot = span.extensions_mut().remove::<Slot>();
        if let Some(Slot(state)) = slot
            && let State::Running(running) = state.take()
        {
            running.end(span.name());
        }
    }
}
