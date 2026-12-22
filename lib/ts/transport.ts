// The transports: GraphQL over HTTP (with REST, MCP and SSE), in process,
// and over WebSockets.

import type { Engine, Listener } from "#wasm";
import { readBody, tooLarge } from "./body";
import { toNodeHandler } from "./node";

/** A GraphQL operation to run, as sent over HTTP. */
export type GraphQLRequest = {
  query: string;
  variables?: Record<string, unknown> | null;
  operationName?: string | null;
};

/** The result of a GraphQL operation. */
export type GraphQLResponse = {
  data?: any;
  errors?: {
    message: string;
    path?: (string | number)[];
    locations?: unknown;
    /** Holds the error `code`; check it to tell kinds of errors apart. */
    extensions?: Record<string, unknown>;
  }[];
};

/** The WebSocket subprotocol to accept when you upgrade a connection. */
export const WEBSOCKET_PROTOCOL = "graphql-transport-ws";

type WebSocketLike = {
  send(data: string): void;
  close(code?: number, reason?: string): void;
  addEventListener(
    type: "message",
    listener: (event: { data: unknown }) => void,
  ): void;
  addEventListener(type: "close", listener: () => void): void;
};

type ContextExtra<Event> = {
  event?: Event;
  connectionParams?: Record<string, unknown>;
  /** The request came over MCP: an AI agent calls. */
  mcp?: boolean;
};

/**
 * The responses of a running subscription, waiting to be read. Built
 * apart from the listener: the engine holds `push` and `end`, and they
 * must not keep the listener alive, so an iterator nobody reads any more
 * is collected and its subscription stops.
 */
function responseInbox() {
  const queue: GraphQLResponse[] = [];
  let done = false;
  let wake: (() => void) | undefined;
  return {
    push: (json: string) => {
      queue.push(JSON.parse(json));
      wake?.();
    },
    end: () => {
      done = true;
      wake?.();
    },
    ended: () => done,
    next: async (): Promise<IteratorResult<GraphQLResponse>> => {
      while (queue.length === 0 && !done)
        await new Promise<void>((r) => (wake = r));
      wake = undefined;
      const value = queue.shift();
      return value ? { value, done: false } : { value: undefined, done: true };
    },
  };
}

export function createTransport<Ctx, Event>(
  engine: () => Engine,
  buildContext:
    | ((request: Request, extra: ContextExtra<Event>) => Ctx | Promise<Ctx>)
    | undefined,
) {
  const makeContext = (request: Request, extra: ContextExtra<Event>) =>
    buildContext ? buildContext(request, extra) : ({} as Ctx);

  /**
   * Runs a GraphQL operation in process, as the caller `context` describes.
   *
   * @example
   * ```ts
   * const { data } = await r.execute({ query: "{ users { id } }" }, ctx);
   * ```
   */
  async function execute(
    request: GraphQLRequest,
    context: Ctx,
  ): Promise<GraphQLResponse> {
    const e = engine();
    const session = e.session(context);
    const result = await e.execute(
      session,
      request.query,
      request.variables ? JSON.stringify(request.variables) : undefined,
      request.operationName ?? undefined,
    );
    return JSON.parse(result);
  }

  /**
   * Serves the API over HTTP on servers that speak web `Request` and
   * `Response`. On Node's `http` or Express use `handleNode`.
   *
   * Pass the framework's event as second argument to read it in `context`.
   *
   * @example
   * ```ts
   * export default { fetch: r.handle };
   * ```
   */
  async function handle(request: Request, event?: Event): Promise<Response> {
    const e = engine();
    const headers = [...request.headers].flat();
    const body =
      request.method === "GET" || request.method === "HEAD"
        ? ""
        : await readBody(request, e.maxBodyBytes());
    if (body === undefined) return tooLarge(e.maxBodyBytes()!);
    const mcp = e.isMcpUrl(request.url);
    const context = () =>
      makeContext(request, mcp ? { mcp, event } : { event });
    const res = await e.handle(
      request.method,
      request.url,
      headers,
      body,
      context,
    );
    if (res.events) {
      // a subscription: server-sent events until the client goes away
      const events: Listener = res.events;
      const encoder = new TextEncoder();
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          events.start(
            (chunk: string) => controller.enqueue(encoder.encode(chunk)),
            () => controller.close(),
          );
        },
        cancel() {
          events.close();
        },
      });
      request.signal?.addEventListener("abort", () => events.close());
      return new Response(stream, { status: res.status, headers: res.headers });
    }
    return new Response(res.status === 204 ? null : res.body, {
      status: res.status,
      headers: res.headers,
    });
  }

  /**
   * Runs a subscription in process, as the caller `context` describes. Stop
   * it with `break`.
   *
   * @example
   * ```ts
   * const query = "subscription { users { id } }";
   * for await (const { data } of r.subscribe({ query }, ctx)) console.log(data);
   * ```
   */
  function subscribe(
    request: GraphQLRequest,
    context: Ctx,
  ): AsyncIterableIterator<GraphQLResponse> {
    const e = engine();
    const listener = e.subscribe(
      e.session(context),
      request.query,
      request.variables ? JSON.stringify(request.variables) : undefined,
      request.operationName ?? undefined,
    );
    const inbox = responseInbox();
    listener.start(inbox.push, inbox.end);
    return {
      [Symbol.asyncIterator]() {
        return this;
      },
      next: inbox.next,
      async return() {
        if (!inbox.ended()) listener.close();
        inbox.end();
        return { value: undefined, done: true };
      },
    };
  }

  /**
   * Serves the API over a WebSocket on servers with socket handlers.
   * Create it in `open` and pass it every message and the close.
   *
   * @example
   * ```ts
   * const conn = r.websocket(ws, upgradeRequest);
   * conn.message(data);
   * conn.close();
   * ```
   */
  function websocket(
    socket: {
      send(data: string): void;
      close(code?: number, reason?: string): void;
    },
    request?: Request,
    event?: Event,
  ) {
    const e = engine();
    const origin = request?.headers.get("origin") ?? undefined;
    const host =
      request?.headers.get("host") ??
      (request ? new URL(request.url).host : undefined);
    if (!e.websocketOriginAllowed(origin, host)) {
      // another site's page: it would act with this browser's cookies
      socket.close(4403, "Forbidden");
      return { message: () => {}, close: () => {} };
    }
    const conn = e.websocket(
      (connectionParams: Record<string, unknown> | null) =>
        makeContext(request ?? new Request("http://localhost/"), {
          connectionParams: connectionParams ?? undefined,
          event,
        }),
      (data: string) => socket.send(data),
      (code: number, reason: string) => socket.close(code, reason),
    );
    return {
      message: (data: string | ArrayBuffer | Uint8Array) =>
        conn.receive(
          typeof data === "string" ? data : new TextDecoder().decode(data),
        ),
      close: () => conn.close(),
    };
  }

  /**
   * Serves the API over a standard `WebSocket`, as Deno, Cloudflare Workers
   * and `ws` provide.
   *
   * @example
   * ```ts
   * const { socket, response } = Deno.upgradeWebSocket(request, {
   *   protocol: WEBSOCKET_PROTOCOL,
   * });
   * r.handleWebSocket(socket, request);
   * ```
   */
  function handleWebSocket(
    socket: WebSocketLike,
    request?: Request,
    event?: Event,
  ) {
    const conn = websocket(socket, request, event);
    socket.addEventListener("message", (event: { data: unknown }) =>
      conn.message(event.data as string | ArrayBuffer),
    );
    socket.addEventListener("close", () => conn.close());
  }

  /**
   * Serves the API over HTTP on Node's `http` server, or as middleware in
   * Express.
   *
   * @example
   * ```ts
   * createServer(r.handleNode).listen(3000);
   * ```
   */
  const handleNode = toNodeHandler((request) => handle(request));

  return {
    execute,
    handle,
    handleNode,
    subscribe,
    websocket,
    handleWebSocket,
  };
}
