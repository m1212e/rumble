// The options of rumble(). The engine reads them itself (options.rs in
// rumble-wasm); `otel` and `logger` become its `telemetry`.

import type { Options, RestConfig, Toggle, WebhookOptions } from "#wasm";
import type { PubSub } from "./pubsub";
import type { LoggerOptions, OtelOptions } from "./telemetry";

/** An MCP tool call, as passed to `onMcpCall`. */
export type McpCall = {
  tool: string;
  arguments: unknown;
  outcome: "done" | "failed";
  error?: string;
};

/** Extra details `onError` gets about an error. */
export type ErrorInfo = {
  /** The OpenTelemetry trace id of the failed operation, when `otel` is on. */
  traceId?: string;
};

/** The options you pass to `rumble()`. */
export type RumbleOptions<
  DB,
  Ctx,
  Action extends string,
  Event = unknown,
> = Omit<Options, "rest"> & {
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
    extra: {
      event?: Event;
      connectionParams?: Record<string, unknown>;

      /** Whether the request came in over MCP. */
      mcp?: boolean;
    },
  ) => Ctx | Promise<Ctx>;

  /**
   * Marks requests as coming from an AI agent, so `hideFromAI()` applies to
   * them. MCP requests always count as AI.
   *
   * @example
   * ```ts
   * isAI: (ctx) => ctx.agent,
   * ```
   */
  isAI?: (context: Ctx) => boolean;

  /**
   * Shares changes between server instances so subscriptions see writes
   * from all of them. Only needed when you run more than one instance.
   *
   * @example
   * ```ts
   * pubsub: postgresPubSub(pool),
   * ```
   */
  pubsub?: PubSub;

  /**
   * The actions your ability rules can allow.
   *
   * @default ["read", "create", "update", "delete"]
   */
  actions?: readonly Action[];

  /**
   * Receives unexpected errors (anything but a `RumbleError`), e.g. to send
   * them to your error tracker.
   *
   * @default logs with `console.error`
   */
  onError?: (message: string, info: ErrorInfo) => void;

  /**
   * Runs after every MCP tool call, e.g. to keep an audit log of what agents
   * did.
   */
  onMcpCall?: (call: McpCall, ctx: Ctx) => void;

  /**
   * Serves a REST API next to GraphQL. Add `webhooks` to let clients
   * subscribe with a callback URL.
   *
   * @example
   * ```ts
   * rest: { basePath: "/api", webhooks: true },
   * ```
   */
  rest?: Toggle<RestConfig & { webhooks?: boolean | WebhookOptions }>;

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
