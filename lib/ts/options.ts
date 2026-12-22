// The options of rumble() and how they configure the engine.

import {
  type EngineBuilder,
  type Options,
  type RestConfig,
  readUiAsset,
  type Toggle,
} from "#wasm";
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
  outcome: "done" | "preview" | "failed";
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

async function postJson(url: string, body: unknown) {
  const res = await fetch(url, {
    method: "POST",
    body: JSON.stringify(body),
    headers: { "content-type": "application/json" },
  });
  await res.body?.cancel();
  if (!res.ok) {
    throw new Error(
      `Failed to send data to ${url}: ${res.status} ${res.statusText}`,
    );
  }
}

/** Resolves after `ms` without keeping the process alive (any length). */
function sleep(ms: number): Promise<void> {
  const max = 2 ** 31 - 1; // setTimeout's limit
  return new Promise<void>((resolve) => {
    const timer: any = setTimeout(resolve, Math.min(ms, max));
    timer?.unref?.();
  }).then(() => (ms > max ? sleep(ms - max) : undefined));
}

/** The engine's part of the `rest` option, and the webhooks TS delivers. */
function splitRest(option: AnyOptions["rest"]) {
  if (typeof option !== "object") {
    return [option, undefined] as const;
  }
  const { webhooks, ...rest } = option;
  return [rest, webhooks] as const;
}

/** MCP confirmation tokens are signed with a random secret by default. */
function withConfirmSecret(mcp: AnyOptions["mcp"]): AnyOptions["mcp"] {
  if (!mcp) {
    return mcp;
  }
  const config = mcp === true ? {} : mcp;
  return {
    ...config,
    confirmSecret: config.confirmSecret ?? crypto.randomUUID(),
  } as AnyOptions["mcp"];
}

/** Applies the engine-wide options to the builder. */
export async function configure(builder: EngineBuilder, options: AnyOptions) {
  const apiDocs =
    options.apiDocs ?? globalThis.process?.env?.NODE_ENV === "development";
  const [rest, webhooks] = splitRest(options.rest);
  builder.configure({
    defaultLimit: options.defaultLimit,
    search: options.search,
    apiDocs,
    limits: options.limits,
    cors: options.cors,
    compression: options.compression,
    rest,
    mcp: withConfirmSecret(options.mcp),
    maxSubscriptionLifetimeSeconds: options.maxSubscriptionLifetimeSeconds,
    subscriptionDebounceMs: options.subscriptionDebounceMs,
    multiplexSubscriptions: options.multiplexSubscriptions,
    changeFeed: options.changeFeed,
  });
  builder.timers(sleep);
  if (apiDocs && readUiAsset) {
    builder.uiAssets(readUiAsset);
  }
  if (webhooks) {
    configureWebhooks(builder, webhooks);
  }
  const report = options.onError ?? logError;
  builder.onError(report);
  if (options.onMcpCall) {
    builder.onMcpCall(options.onMcpCall);
  }
  const onError = (message: string) => report(message, {});
  await configureTelemetry(builder, options);
  const instance = crypto.randomUUID();
  const pubsub = options.pubsub;
  if (pubsub) {
    builder.onChange(batchedPublish(pubsub, instance, onError));
  }
  if (options.isAI) {
    builder.isAI(options.isAI);
  }
  return { apiDocs, onError, instance };
}

function logError(message: string, info: ErrorInfo) {
  console.error(
    "rumble:",
    message,
    ...(info.traceId ? [`(trace ${info.traceId})`] : []),
  );
}

async function configureTelemetry(builder: EngineBuilder, options: AnyOptions) {
  const hooks = await telemetryHooks(options.otel, options.logger);
  if (!hooks) {
    return;
  }
  builder.telemetry(
    hooks.start,
    hooks.set,
    hooks.end,
    hooks.includeDocument,
    hooks.includeVariables,
    hooks.traceId,
  );
}

function configureWebhooks(
  builder: EngineBuilder,
  option: true | WebhookOptions,
) {
  const hooks = option === true ? {} : option;
  const seconds = hooks.maxSubscriptionWebhookLifetimeSeconds;
  builder.webhooks(
    hooks.send ?? postJson,
    sleep,
    () => crypto.randomUUID(),
    seconds !== undefined ? seconds * 1000 : undefined,
    hooks.terminationMessage,
  );
}
