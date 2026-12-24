// Maps the engine's spans to OpenTelemetry and log lines. The engine keeps
// what `start` returns for a span and passes it back.

import type { Span, Tracer } from "@opentelemetry/api";
import type { Telemetry } from "#wasm";

/**
 * A logger rumble writes one line per operation to. pino fits as is.
 */
export type RumbleLogger = {
  info(fields: Record<string, unknown>, message: string): void;
  error(fields: Record<string, unknown>, message: string): void;
};

type Variables = Record<string, unknown>;

/**
 * Records operation variables. Pass a function to redact them.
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
  boolean | ((variables: Variables) => Variables | undefined);

/**
 * Traces every operation with OpenTelemetry.
 *
 * @example
 * ```ts
 * const r = await rumble({ db, otel: { tracer: trace.getTracer("api") } });
 * ```
 */
export type OtelOptions = {
  /**
   * Turns tracing on or off without removing the options.
   *
   * @default true
   */
  enabled?: boolean;

  /**
   * The tracer to use. Leave it out to use the global tracer provider.
   */
  tracer?: Tracer;

  /**
   * Adds the GraphQL document to each span. Turn it off if documents may
   * hold user data.
   *
   * @default true
   */
  includeDocument?: boolean;

  /**
   * Adds the operation variables to each span. Pass a function to redact
   * them.
   *
   * @default true
   */
  includeVariables?: IncludeVariables;
};

/**
 * Logs one line per finished operation.
 *
 * @example
 * ```ts
 * const r = await rumble({ db, logger: { logger: pino() } });
 * ```
 */
export type LoggerOptions = {
  /**
   * Turns logging on or off without removing the options.
   *
   * @default true
   */
  enabled?: boolean;

  /**
   * The logger to write to.
   */
  logger: RumbleLogger;

  /**
   * Adds the trace id to each line, so logs and traces link up. Needs `otel`.
   *
   * @default true
   */
  injectTraceId?: boolean;

  /**
   * Adds the operation variables to each line. Pass a function to redact
   * them.
   *
   * @default true
   */
  includeVariables?: IncludeVariables;
};

const OPERATION_SPANS = new Set(["graphql.execute", "graphql.subscribe"]);

type Api = typeof import("@opentelemetry/api");

/**
 * A running span of the engine.
 */
type Running = {
  span?: Span;
  name: string;
  attributes: Record<string, any>;
  variables?: Variables;
  started: number;
};

/**
 * The variables a sink may see: a copy, as a redactor may change them.
 */
function redact(variables: Variables | undefined, include?: IncludeVariables) {
  if (!variables || include === false) {
    return undefined;
  }

  return typeof include === "function"
    ? include(structuredClone(variables))
    : variables;
}

/**
 * A variable as a span attribute, which can't be an object or a bigint.
 */
function spanValue(value: unknown): any {
  if (typeof value === "bigint") {
    return String(value);
  }

  if (typeof value !== "object" || value === null) {
    return value;
  }

  try {
    return JSON.stringify(value, (_, v) =>
      typeof v === "bigint" ? String(v) : v,
    );
  } catch {
    // e.g. circular
    return String(value);
  }
}

/**
 * The ids of a span, unless it is a no-op one (no OpenTelemetry SDK runs).
 */
function validContext(api: Api | undefined, span: Span | undefined) {
  const context = span?.spanContext();
  return context && api?.isSpanContextValid(context) ? context : undefined;
}

/**
 * Logs a finished operation.
 */
function logOperation(
  api: Api | undefined,
  options: LoggerOptions,
  { span, name, attributes, variables, started }: Running,
  error: string | null,
) {
  const { "graphql.document": _, ...fields } = attributes;
  fields.durationMs = performance.now() - started;

  const logged = redact(variables, options.includeVariables);
  if (logged && Object.keys(logged).length > 0) {
    fields["graphql.variables"] = logged;
  }

  const context = validContext(api, span);
  if (context && (options.injectTraceId ?? true)) {
    fields.trace_id = context.traceId;
    fields.span_id = context.spanId;
    fields.trace_flags = context.traceFlags;
  }

  const what = name === "graphql.subscribe" ? "subscription" : "execute";
  if (error !== null) {
    options.logger.error({ ...fields, error }, `graphql ${what} failed`);
  } else {
    options.logger.info(fields, `graphql ${what} completed`);
  }
}

/**
 * Builds the engine hooks, or nothing when neither tracing nor logging is on.
 */
export async function telemetryHooks(
  otel: OtelOptions | undefined,
  logger: LoggerOptions | undefined,
): Promise<Telemetry | undefined> {
  const tracing = !!otel && (otel.enabled ?? true);
  const logging = !!logger && (logger.enabled ?? true);
  if (!tracing && !logging) {
    return undefined;
  }

  const api = tracing ? await import("@opentelemetry/api") : undefined;
  const tracer = otel?.tracer ?? api?.trace.getTracer("rumble");

  const startSpan = (
    parent: Running | null,
    name: string,
    attributes: Record<string, any>,
    variables: Variables | undefined,
  ) => {
    if (!api || !tracer) {
      return undefined;
    }

    const attrs = { ...attributes };
    const included = redact(variables, otel?.includeVariables);
    // one attribute per variable, as OpenTelemetry's GraphQL spans have them
    for (const [k, v] of Object.entries(included ?? {})) {
      attrs[`graphql.variables.${k}`] = spanValue(v);
    }

    const active = api.context.active();
    const context = parent?.span
      ? api.trace.setSpan(active, parent.span)
      : active;

    return tracer.startSpan(name, { attributes: attrs }, context);
  };

  return {
    includeDocument: tracing && (otel.includeDocument ?? true),
    includeVariables:
      (tracing && otel.includeVariables !== false) ||
      (logging && logger.includeVariables !== false),
    start(parent: Running | null, name, attributes): Running {
      const { "graphql.variables": variables, ...rest } = attributes;

      return {
        span: startSpan(parent, name, rest, variables),
        name,
        attributes: rest,
        variables,
        started: performance.now(),
      };
    },
    set(running: Running, attributes) {
      Object.assign(running.attributes, attributes);
      running.span?.setAttributes(attributes);
    },
    traceId: (running: Running) => validContext(api, running.span)?.traceId,
    end(running: Running, error) {
      const { span, name } = running;
      if (span && api && error !== null) {
        span.recordException({ name: "GraphQLError", message: error });
        span.setStatus({ code: api.SpanStatusCode.ERROR, message: error });
      }

      span?.end();

      if (logging && OPERATION_SPANS.has(name)) {
        logOperation(api, logger, running, error);
      }
    },
  };
}
