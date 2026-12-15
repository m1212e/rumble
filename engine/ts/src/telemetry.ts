// Maps the engine's spans to OpenTelemetry and log lines. The engine reports
// spans by id; this keeps the OpenTelemetry span (and start time) per id.

import type { Span, Tracer } from "@opentelemetry/api";

/** pino or any logger with these methods. */
export type RumbleLogger = {
  info(fields: Record<string, unknown>, message: string): void;
  error(fields: Record<string, unknown>, message: string): void;
};

type Variables = Record<string, unknown>;
/** `false` drops variables, a function may redact or drop them. */
export type IncludeVariables = boolean | ((variables: Variables) => Variables | undefined);

export type OtelOptions = {
  enabled?: boolean;
  /** Defaults to the global tracer provider's `rumble` tracer. */
  tracer?: Tracer;
  /** Attaches the operation source as `graphql.document` (may hold user data). Default true. */
  includeDocument?: boolean;
  /** Attaches variables as `graphql.variables.<name>`. Default true. */
  includeVariables?: IncludeVariables;
};

export type LoggerOptions = {
  enabled?: boolean;
  logger: RumbleLogger;
  /** Adds `trace_id`, `span_id` and `trace_flags` when tracing is on. Default true. */
  injectTraceId?: boolean;
  /** Adds the variables as `graphql.variables`. Default true. */
  includeVariables?: IncludeVariables;
};

type Hooks = {
  start(parent: number | null, name: string, attributes: Record<string, unknown>): number;
  set(id: number, attributes: Record<string, unknown>): void;
  end(id: number, error: string | null): void;
  includeDocument: boolean;
  includeVariables: boolean;
};

const VARIABLE = "graphql.variables.";
const OPERATION_SPANS = new Set(["graphql.execute", "graphql.subscribe"]);

const filterVariables = (attributes: Record<string, unknown>, include: IncludeVariables | undefined) => {
  const variables: Variables = {};
  const rest: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(attributes)) {
    if (k.startsWith(VARIABLE)) variables[k.slice(VARIABLE.length)] = v;
    else rest[k] = v;
  }
  if (include === false) return { rest, variables: undefined };
  const kept = typeof include === "function" ? include(variables) : variables;
  return { rest, variables: kept };
};

/** Builds the engine hooks, or nothing when neither tracing nor logging is on. */
export async function telemetryHooks(
  otel: OtelOptions | undefined,
  logger: LoggerOptions | undefined,
): Promise<Hooks | undefined> {
  const tracing = !!otel && (otel.enabled ?? true);
  const logging = !!logger && (logger.enabled ?? true);
  if (!tracing && !logging) return undefined;
  const api = tracing ? await import("@opentelemetry/api") : undefined;
  const tracer = tracing ? (otel?.tracer ?? api!.trace.getTracer("rumble")) : undefined;

  type Entry = { span?: Span; name: string; attributes: Record<string, unknown>; started: number };
  const spans = new Map<number, Entry>();
  let next = 1;

  return {
    includeDocument: tracing && (otel?.includeDocument ?? true),
    includeVariables:
      (tracing && otel?.includeVariables !== false) || (logging && logger?.includeVariables !== false),
    start(parent, name, attributes) {
      const id = next++;
      let span: Span | undefined;
      if (tracer && api) {
        const parentSpan = parent === null ? undefined : spans.get(parent)?.span;
        const ctx = parentSpan ? api.trace.setSpan(api.context.active(), parentSpan) : api.context.active();
        const { rest, variables } = filterVariables(attributes, otel?.includeVariables);
        const attrs: Record<string, any> = { ...rest };
        for (const [k, v] of Object.entries(variables ?? {})) {
          attrs[`${VARIABLE}${k}`] = typeof v === "object" && v !== null ? JSON.stringify(v) : v;
        }
        span = tracer.startSpan(name, { attributes: attrs }, ctx);
      }
      spans.set(id, { span, name, attributes, started: performance.now() });
      return id;
    },
    set(id, attributes) {
      const entry = spans.get(id);
      if (!entry) return;
      Object.assign(entry.attributes, attributes);
      entry.span?.setAttributes(attributes as Record<string, any>);
    },
    end(id, error) {
      const entry = spans.get(id);
      if (!entry) return;
      spans.delete(id);
      if (entry.span && api) {
        if (error !== null) {
          entry.span.recordException({ name: "GraphQLError", message: error });
          entry.span.setStatus({ code: api.SpanStatusCode.ERROR, message: error });
        }
        entry.span.end();
      }
      if (logging && OPERATION_SPANS.has(entry.name)) {
        const { rest, variables } = filterVariables(entry.attributes, logger!.includeVariables);
        const fields: Record<string, unknown> = { ...rest, durationMs: performance.now() - entry.started };
        delete fields["graphql.document"];
        if (variables && Object.keys(variables).length > 0) fields["graphql.variables"] = variables;
        if (entry.span && (logger!.injectTraceId ?? true)) {
          const sc = entry.span.spanContext();
          Object.assign(fields, { trace_id: sc.traceId, span_id: sc.spanId, trace_flags: sc.traceFlags });
        }
        const what = entry.name === "graphql.subscribe" ? "subscription" : "execute";
        if (error !== null) logger!.logger.error({ ...fields, error }, `graphql ${what} failed`);
        else logger!.logger.info(fields, `graphql ${what} completed`);
      }
    },
  };
}
