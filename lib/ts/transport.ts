// The transports: GraphQL over HTTP (with REST, MCP and SSE), in process,
// and over WebSockets.

import type { Engine, Listener } from "#wasm";
import { readBody, tooLarge } from "./body";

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

/** What we use of a crossws `Peer`, so crossws stays optional. */
type WebSocketPeer = {
  request?: Request;
  send(data: string): unknown;
  close(code?: number, reason?: string): void;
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
      while (queue.length === 0 && !done) {
        await new Promise<void>((r) => (wake = r));
      }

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

  async function handle(request: Request, event?: Event): Promise<Response> {
    const e = engine();
    const headers = [...request.headers].flat();
    const body =
      request.method === "GET" || request.method === "HEAD"
        ? ""
        : await readBody(request, e.maxBodyBytes());

    if (body === undefined) {
      return tooLarge(e.maxBodyBytes()!);
    }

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
        if (!inbox.ended()) {
          listener.close();
        }

        inbox.end();
        return { value: undefined, done: true };
      },
    };
  }

  /** Connects a peer to the engine, unless another site's page opened it. */
  function connect(peer: WebSocketPeer) {
    const e = engine();
    const { request } = peer;
    const origin = request?.headers.get("origin") ?? undefined;
    const host =
      request?.headers.get("host") ??
      (request ? new URL(request.url).host : undefined);

    if (!e.websocketOriginAllowed(origin, host)) {
      // it would act with this browser's cookies
      peer.close(4403, "Forbidden");
      return undefined;
    }

    return e.websocket(
      (connectionParams: Record<string, unknown> | null) =>
        makeContext(request ?? new Request("http://localhost/"), {
          connectionParams: connectionParams ?? undefined,
        }),
      (data: string) => peer.send(data),
      (code: number, reason: string) => peer.close(code, reason),
    );
  }

  const connections = new WeakMap<WebSocketPeer, ReturnType<typeof connect>>();
  const websocketHooks = {
    upgrade(request: Request) {
      const offered = request.headers.get("sec-websocket-protocol") ?? "";

      // browsers drop the connection when the server picks none of their offers
      return offered.split(",").some((p) => p.trim() === WEBSOCKET_PROTOCOL)
        ? { protocol: WEBSOCKET_PROTOCOL }
        : undefined;
    },
    open(peer: WebSocketPeer) {
      connections.set(peer, connect(peer));
    },
    message(peer: WebSocketPeer, message: { text(): string }) {
      connections.get(peer)?.receive(message.text());
    },
    close(peer: WebSocketPeer) {
      connections.get(peer)?.close();
    },
  };

  return {
    execute,
    handle,
    subscribe,
    websocketHooks,
  };
}
