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

/** One MCP tool call, as `onMcpCall` sees it. */
export type McpCall = {
  tool: string;
  arguments: unknown;
  outcome: "done" | "preview" | "failed";
  error?: string;
};

/** What `onError` learns about an error besides its message. */
export type ErrorInfo = {
  /** The OpenTelemetry trace of the failed operation, with `otel` on. */
  traceId?: string;
};

export type WebhookOptions = {
  /** Stops a subscription after this many seconds. */
  maxSubscriptionWebhookLifetimeSeconds?: number;
  /**
   * Sends `{ extensions: { webhook: { termination } } }` when a subscription
   * stops: `true` with `{ reason }`, a string as the reason, or a function
   * of the reason building `termination`.
   */
  terminationMessage?: boolean | string | ((reason: string) => unknown);
  /** Delivers one message; throw to stop the subscription. Default: `fetch` POST of JSON. */
  send?: (url: string, body: unknown) => Promise<void>;
};

/**
 * The options of `rumble()`. Those that are data (`rest`, `mcp`, `cors`,
 * `limits`, `search`, ...) are the engine's `Options`, typed from its Rust
 * source; the rest are functions and types only TypeScript knows.
 */
export type RumbleOptions<
  DB,
  Ctx,
  Action extends string,
  Event = unknown,
> = Omit<Options, "rest"> & {
  /** A drizzle instance created with `relations` (node-postgres). */
  db: DB;
  /**
   * Builds the context of a request; ability rules and resolvers get it.
   * For a WebSocket, `request` is the upgrade request and `connectionParams`
   * what the client sent when connecting (e.g. a token). `event` is what
   * you passed to `handle` besides the request, e.g. SvelteKit's
   * `RequestEvent` with its `locals`.
   */
  context?: (
    request: Request,
    extra: {
      event?: Event;
      connectionParams?: Record<string, unknown>;
      /** The request came over MCP: an AI agent calls. */
      mcp?: boolean;
    },
  ) => Ctx | Promise<Ctx>;
  /**
   * Tells AI callers apart by their context, e.g. an agent's token on the
   * GraphQL endpoint. Requests over MCP always are AI callers. AI callers
   * never see what `abilityBuilder.<table>.hideFromAI()` hides.
   */
  isAI?: (context: Ctx) => boolean;
  /**
   * Shares changes with other instances of the server, so subscriptions see
   * writes made anywhere: `postgresPubSub(pool)`, `redisPubSub(...)` or your
   * own. Not needed for a single instance.
   */
  pubsub?: PubSub;
  /** The actions abilities can grant. */
  actions?: readonly Action[];
  /**
   * Sees every unexpected error (anything but a `RumbleError`: database
   * failures, bugs in resolvers). Clients get "Unexpected error." for them
   * unless `apiDocs` is on. Defaults to logging with `console.error`.
   * `info.traceId` names the OpenTelemetry trace of the failed operation
   * (with `otel` on), so the log line and the trace find each other.
   */
  onError?: (message: string, info: ErrorInfo) => void;
  /**
   * Sees every MCP tool call with the caller's context, e.g. for an audit
   * log of what agents did. `outcome` is `done`, `preview` (a mutation with
   * `mcp: { confirm: true }` that was not confirmed yet) or `failed`.
   */
  onMcpCall?: (call: McpCall, ctx: Ctx) => void;
  /** As in `Options`, plus `webhooks`: subscriptions delivered to URLs, as SOFA did (`POST {basePath}/webhook`). */
  rest?: Toggle<RestConfig & { webhooks?: boolean | WebhookOptions }>;
  /**
   * OpenTelemetry tracing: spans for operations (`graphql.execute`,
   * `graphql.subscribe`, `graphql.subscribe.event`), ability checks
   * (`rumble.abilities.prepare`) and application filters
   * (`rumble.filters.apply`), the same for every transport
   * (`rumble.transport`). Needs `@opentelemetry/api`.
   */
  otel?: OtelOptions;
  /** Structured logs of every operation, e.g. with pino. */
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
  if (!res.ok)
    throw new Error(
      `Failed to send data to ${url}: ${res.status} ${res.statusText}`,
    );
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
  if (typeof option !== "object") return [option, undefined] as const;
  const { webhooks, ...rest } = option;
  return [rest, webhooks] as const;
}

/** MCP confirmation tokens are signed with a random secret by default. */
function withConfirmSecret(mcp: AnyOptions["mcp"]): AnyOptions["mcp"] {
  if (!mcp) return mcp;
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
  if (apiDocs && readUiAsset) builder.uiAssets(readUiAsset);
  if (webhooks) configureWebhooks(builder, webhooks);
  const report = options.onError ?? logError;
  builder.onError(report);
  if (options.onMcpCall) builder.onMcpCall(options.onMcpCall);
  const onError = (message: string) => report(message, {});
  await configureTelemetry(builder, options);
  const instance = crypto.randomUUID();
  const pubsub = options.pubsub;
  if (pubsub) {
    builder.onChange(batchedPublish(pubsub, instance, onError));
  }
  if (options.isAI) builder.isAI(options.isAI);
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
  if (!hooks) return;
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
