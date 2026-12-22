// Maps the engine's spans to OpenTelemetry and log lines. The engine reports
// spans by id; this keeps the OpenTelemetry span (and start time) per id.

import type { Span, Tracer } from "@opentelemetry/api";

/** A logger rumble writes one line per operation to. pino fits as is. */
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

  /** The tracer to use. Leave it out to use the global tracer provider. */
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

  /** The logger to write to. */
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

type Hooks = {
  start(
    parent: number | null,
    name: string,
    attributes: Record<string, unknown>,
  ): number;
  set(id: number, attributes: Record<string, unknown>): void;
  end(id: number, error: string | null): void;

  /** The trace of a running span, for error reports. */
  traceId(id: number): string | undefined;
  includeDocument: boolean;
  includeVariables: boolean;
};

const VARIABLE = "graphql.variables.";
const OPERATION_SPANS = new Set(["graphql.execute", "graphql.subscribe"]);

const filterVariables = (
  attributes: Record<string, unknown>,
  include: IncludeVariables | undefined,
) => {
  const variables: Variables = {};
  const rest: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(attributes)) {
    if (k.startsWith(VARIABLE)) {
      variables[k.slice(VARIABLE.length)] = v;
    } else {
      rest[k] = v;
    }
  }

  if (include === false) {
    return { rest, variables: undefined };
  }

  const kept = typeof include === "function" ? include(variables) : variables;
  return { rest, variables: kept };
};

type Entry = {
  span?: Span;
  name: string;
  attributes: Record<string, unknown>;
  started: number;
};

type Api = typeof import("@opentelemetry/api");

/** Span attributes with the variables flattened as `graphql.variables.*`. */
function spanAttributes(
  attributes: Record<string, unknown>,
  include: IncludeVariables | undefined,
) {
  const { rest, variables } = filterVariables(attributes, include);
  const attrs: Record<string, any> = { ...rest };
  for (const [k, v] of Object.entries(variables ?? {})) {
    attrs[`${VARIABLE}${k}`] =
      typeof v === "object" && v !== null ? JSON.stringify(v) : v;
  }

  return attrs;
}

function endSpan(api: Api, span: Span, error: string | null) {
  if (error !== null) {
    span.recordException({ name: "GraphQLError", message: error });
    span.setStatus({ code: api.SpanStatusCode.ERROR, message: error });
  }

  span.end();
}

/** Logs a finished operation. */
function logOperation(
  logger: LoggerOptions,
  entry: Entry,
  error: string | null,
) {
  const { rest, variables } = filterVariables(
    entry.attributes,
    logger.includeVariables,
  );

  const fields: Record<string, unknown> = {
    ...rest,
    durationMs: performance.now() - entry.started,
  };

  delete fields["graphql.document"];

  if (variables && Object.keys(variables).length > 0) {
    fields["graphql.variables"] = variables;
  }

  if (entry.span && (logger.injectTraceId ?? true)) {
    const sc = entry.span.spanContext();
    Object.assign(fields, {
      trace_id: sc.traceId,
      span_id: sc.spanId,
      trace_flags: sc.traceFlags,
    });
  }

  const what = entry.name === "graphql.subscribe" ? "subscription" : "execute";
  if (error !== null) {
    logger.logger.error({ ...fields, error }, `graphql ${what} failed`);
  } else {
    logger.logger.info(fields, `graphql ${what} completed`);
  }
}

/** Builds the engine hooks, or nothing when neither tracing nor logging is on. */
export async function telemetryHooks(
  otel: OtelOptions | undefined,
  logger: LoggerOptions | undefined,
): Promise<Hooks | undefined> {
  const tracing = !!otel && (otel.enabled ?? true);
  const logging = !!logger && (logger.enabled ?? true);
  if (!tracing && !logging) {
    return undefined;
  }

  const api = tracing ? await import("@opentelemetry/api") : undefined;
  const tracer = tracing
    ? (otel?.tracer ?? api!.trace.getTracer("rumble"))
    : undefined;

  const spans = new Map<number, Entry>();
  let next = 1;
  const startSpan = (
    parent: number | null,
    name: string,
    attributes: Record<string, unknown>,
  ) => {
    if (!tracer || !api) {
      return undefined;
    }

    const parentSpan = parent === null ? undefined : spans.get(parent)?.span;
    const ctx = parentSpan
      ? api.trace.setSpan(api.context.active(), parentSpan)
      : api.context.active();

    const attrs = spanAttributes(attributes, otel?.includeVariables);
    return tracer.startSpan(name, { attributes: attrs }, ctx);
  };

  return {
    includeDocument: tracing && (otel?.includeDocument ?? true),
    includeVariables:
      (tracing && otel?.includeVariables !== false) ||
      (logging && logger?.includeVariables !== false),
    start(parent, name, attributes) {
      const id = next++;
      const span = startSpan(parent, name, attributes);
      spans.set(id, { span, name, attributes, started: performance.now() });
      return id;
    },
    set(id, attributes) {
      const entry = spans.get(id);
      if (!entry) {
        return;
      }

      Object.assign(entry.attributes, attributes);
      entry.span?.setAttributes(attributes as Record<string, any>);
    },
    traceId(id) {
      return spans.get(id)?.span?.spanContext().traceId;
    },
    end(id, error) {
      const entry = spans.get(id);
      if (!entry) {
        return;
      }

      spans.delete(id);

      if (entry.span && api) {
        endSpan(api, entry.span, error);
      }

      if (logging && OPERATION_SPANS.has(entry.name)) {
        logOperation(logger!, entry, error);
      }
    },
  };
}
