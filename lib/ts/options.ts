// The options of rumble() and how they configure the engine.

import { omit } from "es-toolkit";
import {
  type EngineOptions,
  type Options,
  type RestConfig,
  readUiAsset,
  type Toggle,
  type Webhooks,
} from "#wasm";
import { nanoid, postJson, sleep } from "./helpers";
import { batchedPublish, type PubSub } from "./pubsub";
import {
  type LoggerOptions,
  type OtelOptions,
  telemetryHooks,
} from "./telemetry";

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

/** Configures webhook subscriptions (`rest: { webhooks: { ... } }`). */
export type WebhookOptions = {
  /** Ends each webhook subscription after this many seconds. */
  maxSubscriptionWebhookLifetimeSeconds?: number;

  /**
   * Sends a last message to the webhook when its subscription ends.
   *
   * @example
   * ```ts
   * terminationMessage: (reason) => ({ reason, at: Date.now() }),
   * ```
   */
  terminationMessage?: boolean | string | ((reason: string) => unknown);

  /**
   * Delivers a message to the webhook URL. Throw to end the subscription.
   *
   * @default a JSON `POST` with `fetch`
   */
  send?: (url: string, body: unknown) => Promise<void>;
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

type AnyOptions = RumbleOptions<any, any, any, any>;

/** Translates the options of `rumble()` for the engine. */
export async function toEngineOptions(options: AnyOptions) {
  const { rest, pubsub } = options;
  const instance = nanoid();
  const report = options.onError ?? logError;
  const onError = (message: string) => report(message, {});
  const apiDocs =
    options.apiDocs ?? globalThis.process?.env?.NODE_ENV === "development";

  const engineOptions: EngineOptions = {
    data: {
      ...options,
      apiDocs,
      // the webhooks hold functions, the engine gets them below
      rest: typeof rest === "object" ? omit(rest, ["webhooks"]) : rest,
    },
    sleep,
    onError: report,
    onMcpCall: options.onMcpCall,
    onChange: pubsub && batchedPublish(pubsub, instance, onError),
    isAI: options.isAI,
    readUiAsset: apiDocs ? readUiAsset : undefined,
    telemetry: await telemetryHooks(options.otel, options.logger),
    webhooks: typeof rest === "object" ? webhooks(rest.webhooks) : undefined,
  };

  return { engineOptions, onError, instance };
}

function logError(message: string, info: ErrorInfo) {
  console.error(
    "rumble:",
    message,
    ...(info.traceId ? [`(trace ${info.traceId})`] : []),
  );
}

function webhooks(
  option: boolean | WebhookOptions | undefined,
): Webhooks | undefined {
  if (!option) {
    return undefined;
  }

  const options = option === true ? {} : option;

  return {
    send: options.send ?? postJson,
    newId: () => nanoid(),
    maxLifetimeSeconds: options.maxSubscriptionWebhookLifetimeSeconds,
    termination: options.terminationMessage,
  };
}
