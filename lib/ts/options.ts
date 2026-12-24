// The options of rumble() that depend on the app's own types (its database,
// context and actions). The others come from Rust (`Options` in rumble,
// `JsOptions` in rumble-wasm), docs included.

import type { JsOptions, McpCall, Options } from "#wasm";
import type { LoggerOptions, OtelOptions } from "./telemetry";

/**
 * What `context` gets besides the request.
 */
export type ContextExtra<Event> = {
  event?: Event;
  connectionParams?: Record<string, unknown>;

  /**
   * Whether the request came in over MCP.
   */
  mcp?: boolean;
};

/**
 * The options you pass to `rumble()`.
 */
export type RumbleOptions<
  DB,
  Ctx,
  Action extends string,
  Event = unknown,
> = Omit<Options, "rest"> &
  Pick<JsOptions, "onError" | "pubsub" | "rest"> & {
    /**
     * Your Drizzle instance, created with `relations`.
     *
     * @example
     * ```ts
     * db: drizzle({ client: pool, relations }),
     * ```
     */
    db: DB;

    /**
     * Builds the per-request context that ability rules and resolvers receive.
     *
     * @example
     * ```ts
     * context: async (request) => ({ userId: await userFrom(request) }),
     * ```
     */
    context?: (
      request: Request,
      extra: ContextExtra<Event>,
    ) => Ctx | Promise<Ctx>;

    /**
     * Marks requests as coming from an AI agent, so `hideFromAI()` applies to
     * them. MCP requests always count as AI, and so does a caller when this
     * throws.
     *
     * @example
     * ```ts
     * isAI: (ctx) => ctx.agent,
     * ```
     */
    isAI?: (context: Ctx) => boolean;

    /**
     * The actions your ability rules can allow.
     *
     * @default ["read", "create", "update", "delete"]
     */
    actions?: readonly Action[];

    /**
     * Runs after every MCP tool call, e.g. to keep an audit log of what agents
     * did.
     */
    onMcpCall?: (call: McpCall, ctx: Ctx) => void;

    /**
     * Traces operations with OpenTelemetry. Needs `@opentelemetry/api`.
     *
     * @example
     * ```ts
     * otel: { tracer: trace.getTracer("api") },
     * ```
     */
    otel?: OtelOptions;

    /**
     * Logs every operation through your logger.
     *
     * @example
     * ```ts
     * logger: { logger: pino() },
     * ```
     */
    logger?: LoggerOptions;
  };
