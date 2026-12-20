// The transports: GraphQL over HTTP (with REST, MCP and SSE), in process,
// and over WebSockets.

import type { Engine, Listener } from "#wasm";
import { readBody, tooLarge } from "./body";

export type GraphQLRequest = {
  query: string;
  variables?: Record<string, unknown> | null;
  operationName?: string | null;
};

export type GraphQLResponse = {
  data?: any;
  errors?: {
    message: string;
    path?: (string | number)[];
    locations?: unknown;
    /** `code` names the kind of error, e.g. `FORBIDDEN` or `TIMEOUT`. */
    extensions?: Record<string, unknown>;
  }[];
};

/** The WebSocket subprotocol rumble speaks. */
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

  /** Runs a GraphQL request for the caller described by `context`. */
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
   * Answers GraphQL over HTTP: GET, POST, CORS and, with `apiDocs`, GraphiQL.
   * `event` reaches `context`, e.g. `handle(event.request, event)` in SvelteKit.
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
   * Runs a subscription (or any operation) for the caller described by
   * `context`: a query's subscription twin yields its result now and again whenever it
   * changes. Stop it with `break` or `return()`.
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
   * Serves GraphQL over a WebSocket (protocol `graphql-transport-ws`, as
   * spoken by the `graphql-ws` client) for runtimes with handler style
   * sockets, like Bun: create the connection in `open`, pass it each
   * `message` and call `close` when the socket closes. `request` is the
   * upgrade request, for the context.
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
   * Serves GraphQL over a standard `WebSocket` (Deno, Cloudflare Workers,
   * Node's `ws`), wiring its events. Accept the upgrade with the
   * `graphql-transport-ws` protocol.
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

  return { execute, handle, subscribe, websocket, handleWebSocket };
}
