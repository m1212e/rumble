//! One span of the engine, on its way to OpenTelemetry and to the log.

use std::fmt::Debug;
use std::sync::Arc;

use js_sys::Object;
use send_wrapper::SendWrapper;
use tracing::field::{Field, Visit};
use tracing_subscriber::registry::{LookupSpan, SpanRef};
use wasm_bindgen::prelude::*;

use super::otel::{OtelSpan, STATUS_ERROR, attribute};
use super::sink::{Log, Sink, is_operation};
use crate::host;
use crate::js::{object, set};

/// What a span recorded.
#[derive(Default)]
pub(super) struct Recorded {
    pub(super) attributes: Vec<(&'static str, JsValue)>,
    pub(super) name: Option<String>,
    pub(super) instance: Option<String>,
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
pub(super) enum State {
    Waiting { sink: Arc<Sink>, parent: Option<OtelSpan>, name: String, recorded: Recorded },
    Running(Running),
}

pub(super) struct Running {
    sink: Arc<Sink>,

    /// Not there when only logging is on.
    pub(super) span: Option<OtelSpan>,

    pub(super) recorded: Recorded,
    started: f64,
}

/// Lives in the span's extensions, which must be `Send`: wasm has one thread.
pub(super) struct Slot(pub(super) SendWrapper<State>);

impl Slot {
    pub(super) fn new(state: State) -> Self {
        Self(SendWrapper::new(state))
    }
}

/// Starts the span on the JS side if it has not yet. Returns its sink and the
/// OpenTelemetry span.
pub(super) fn started<S: for<'a> LookupSpan<'a>>(span: &SpanRef<'_, S>) -> Option<(Arc<Sink>, Option<OtelSpan>)> {
    let slot = span.extensions_mut().remove::<Slot>()?;
    let (running, failed) = match slot.0.take() {
        State::Waiting { sink, parent, name, recorded } => Running::start(sink, parent, &name, recorded),
        State::Running(running) => (running, None),
    };

    let (sink, otel) = (running.sink.clone(), running.span.clone());
    span.extensions_mut().replace(Slot::new(State::Running(running)));

    if let Some(e) = failed {
        sink.report_redactor(otel.as_ref(), e);
    }

    Some((sink, otel))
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

    pub(super) fn end(mut self, name: &str) {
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
            Err(e) => self.sink.report_redactor(self.span.as_ref(), e),
        }

        if log.trace_id
            && let Some(context) = self.sink.span_context(self.span.as_ref())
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
