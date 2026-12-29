//! The options `otel` and `logger`.

use serde::Deserialize;
use tsify::Tsify;
use wasm_bindgen::prelude::*;

use super::otel::OtelApi;
use super::otel::Tracer;
use crate::js::Js;

#[wasm_bindgen(typescript_custom_section)]
const TYPES: &str = r#"
/**
 * A logger rumble writes one line per operation to, and its warnings when it
 * starts. pino fits as is.
 */
export type RumbleLogger = {
    info(fields: Record<string, unknown>, message: string): void;
    warn(fields: Record<string, unknown>, message: string): void;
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
    #[wasm_bindgen(is_type_of = JsValue::is_object)]
    pub type Logger;

    #[wasm_bindgen(method, catch)]
    pub(super) fn info(this: &Logger, fields: &JsValue, message: &str) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch)]
    pub(super) fn warn(this: &Logger, fields: &JsValue, message: &str) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch)]
    pub(super) fn error(this: &Logger, fields: &JsValue, message: &str) -> Result<(), JsValue>;
}

/// Traces every operation with OpenTelemetry.
///
/// @example
/// ```ts
/// const r = await rumble({ db, otel: { tracer: trace.getTracer("api") } });
/// ```
#[derive(Deserialize, Tsify)]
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

    /// The module `@opentelemetry/api`. rumble loads it by itself where the
    /// installed packages are at hand; pass it in a bundle without them.
    ///
    /// @example
    /// ```ts
    /// import * as api from "@opentelemetry/api";
    ///
    /// const r = await rumble({ db, otel: { api } });
    /// ```
    #[tsify(optional, type = "typeof import('@opentelemetry/api')")]
    pub api: Option<Js<OtelApi>>,

    /// Adds the GraphQL document to each span. Those of the generated client
    /// hold no values; turn it off if clients write user data into theirs.
    ///
    /// @default true
    #[tsify(optional)]
    pub include_document: Option<bool>,

    /// Adds the operation variables to each span. They may hold passwords and
    /// personal data: pass a function to redact them. Without them, the message
    /// of an error may still quote a value that was refused.
    ///
    /// @default process.env.NODE_ENV === "development"
    #[tsify(optional, type = "IncludeVariables")]
    pub include_variables: Option<Js<JsValue>>,
}

/// Logs one line per finished operation.
///
/// @example
/// ```ts
/// const r = await rumble({ db, logger: { logger: pino() } });
/// ```
#[derive(Deserialize, Tsify)]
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

    /// Adds the operation variables to each line. They may hold passwords and
    /// personal data: pass a function to redact them. Without them, the message
    /// of an error may still quote a value that was refused.
    ///
    /// @default process.env.NODE_ENV === "development"
    #[tsify(optional, type = "IncludeVariables")]
    pub include_variables: Option<Js<JsValue>>,
}
