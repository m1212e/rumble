//! Where the spans of an engine go, as its options say.

use js_sys::{Function, JSON};
use rumble::engine::TelemetryConfig;
use wasm_bindgen::prelude::*;

use super::options::{Logger, LoggerOptions, OtelOptions};
use super::otel::{OtelApi, OtelSpan, SpanContext, Tracer};
use crate::errors::js_error;
use crate::js::{self, Js};
use crate::options::{in_development, report_error};

/// Where the spans of an engine go.
pub struct Sink {
    pub(super) otel: Option<Otel>,
    pub(super) log: Option<Log>,
    on_error: Option<Js<Function>>,
}

pub(super) struct Otel {
    pub(super) api: Js<OtelApi>,
    pub(super) tracer: Js<Tracer>,
    document: bool,
    pub(super) variables: Variables,
}

pub(super) struct Log {
    pub(super) logger: Js<Logger>,
    pub(super) trace_id: bool,
    pub(super) variables: Variables,
}

/// Which variables of an operation a sink gets.
pub(super) enum Variables {
    All,
    None,
    Redacted(Js<Function>),
}

impl Variables {
    fn new(include: Option<Js<JsValue>>) -> Self {
        // they may hold passwords, so they are not written down by accident
        let Some(include) = include else { return if in_development() { Self::All } else { Self::None } };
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
    pub(super) fn read(&self, json: Option<&str>) -> Result<Vec<(String, JsValue)>, JsValue> {
        let Some(json) = json.filter(|_| self.wanted()) else { return Ok(vec![]) };
        let mut variables = JSON::parse(json)?;
        if let Self::Redacted(redact) = self {
            variables = redact.call1(&JsValue::UNDEFINED, &variables)?;
        }

        Ok(js::entries(&variables))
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
        let otel = otel.filter(|o| o.enabled.unwrap_or(true)).and_then(|options| {
            let api = options.api.or(api)?;

            Some(Otel {
                tracer: options.tracer.unwrap_or_else(|| Js::new(api.trace().get_tracer("rumble"))),
                document: options.include_document.unwrap_or(true),
                variables: Variables::new(options.include_variables),
                api,
            })
        });

        let log = logger.filter(|l| l.enabled.unwrap_or(true)).map(|options| Log {
            logger: options.logger,
            trace_id: options.inject_trace_id.unwrap_or(true),
            variables: Variables::new(options.include_variables),
        });

        (otel.is_some() || log.is_some()).then_some(Self { otel, log, on_error })
    }

    /// What the engine attaches to its operation spans for this sink.
    pub fn config(&self) -> TelemetryConfig {
        TelemetryConfig {
            include_document: self.otel.as_ref().is_some_and(|o| o.document),
            include_variables: self.otel.as_ref().is_some_and(|o| o.variables.wanted())
                || self.log.as_ref().is_some_and(|l| l.variables.wanted()),
            redact: None,
        }
    }

    /// The ids of a span, unless it is a no-op one (no OpenTelemetry SDK runs).
    pub(super) fn span_context(&self, span: Option<&OtelSpan>) -> Option<SpanContext> {
        let context = span?.span_context().ok()??;
        self.otel.as_ref()?.api.is_span_context_valid(&context).then_some(context)
    }

    pub(super) fn trace_id(&self, span: Option<&OtelSpan>) -> Option<String> {
        self.span_context(span)?.trace_id().as_string()
    }

    /// A redactor threw: its sink goes without variables.
    pub(super) fn report_redactor(&self, span: Option<&OtelSpan>, e: JsValue) {
        report_error(self.on_error.as_ref(), &js_error(e), self.trace_id(span));
    }

    /// Writes a warning to the logger; `false` when there is none.
    pub fn warn(&self, message: &str) -> bool {
        self.log.as_ref().is_some_and(|log| log.logger.warn(&js_sys::Object::new(), message).is_ok())
    }

    /// Whether spans called `name` go anywhere: a log line is written per
    /// operation, the steps inside one only go to OpenTelemetry.
    pub(super) fn wants(&self, name: &str) -> bool {
        self.otel.is_some() || is_operation(name)
    }
}

pub(super) fn is_operation(span: &str) -> bool {
    matches!(span, "graphql.execute" | "graphql.subscribe")
}
