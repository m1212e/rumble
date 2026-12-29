// The transports of rumble(): GraphQL over HTTP (with REST, MCP and SSE), in
// process, and over WebSockets. The work happens in Rust (`transport.rs` in
// rumble-wasm).

import type {
  Engine,
  GraphQLRequest,
  GraphQLResponse,
  WebSocketPeer,
  WsConnection,
} from "#wasm";
import type { ContextExtra } from "./options";

/**
 * The WebSocket subprotocol to accept when you upgrade a connection.
 */
export const WEBSOCKET_PROTOCOL = "graphql-transport-ws";

export function createTransport<Ctx, Event>(
  engine: () => Engine,
  buildContext: (
    request: Request,
    extra: ContextExtra<Event>,
  ) => Ctx | Promise<Ctx> = () => ({}) as Ctx,
) {
  const execute = async (
    request: GraphQLRequest,
    context: Ctx,
  ): Promise<GraphQLResponse> => engine().execute(request, context);

  const handle = async (request: Request, event?: Event): Promise<Response> =>
    engine().handle(request, (mcp) =>
      buildContext(request, mcp ? { mcp, event } : { event }),
    );

  function subscribe(
    request: GraphQLRequest,
    context: Ctx,
  ): AsyncIterableIterator<GraphQLResponse> {
    const subscription = engine().subscribe(request, context);

    return {
      [Symbol.asyncIterator]() {
        return this;
      },
      async next() {
        const value = await subscription.next();
        return value
          ? { value, done: false }
          : { value: undefined, done: true };
      },
      async return() {
        subscription.close();
        return { value: undefined, done: true };
      },
    };
  }

  const connections = new WeakMap<WebSocketPeer, WsConnection>();
  const websocketHooks = {
    upgrade(request: Request) {
      const offered = request.headers.get("sec-websocket-protocol") ?? "";

      // browsers drop the connection when the server picks none of their offers
      return offered.split(",").some((p) => p.trim() === WEBSOCKET_PROTOCOL)
        ? { protocol: WEBSOCKET_PROTOCOL }
        : undefined;
    },
    open(peer: WebSocketPeer) {
      const connection = engine().connect(peer, (params) =>
        buildContext(peer.request ?? new Request("http://localhost/"), {
          connectionParams: params ?? undefined,
        }),
      );

      if (connection) {
        connections.set(peer, connection);
      }
    },
    message(peer: WebSocketPeer, message: { text(): string }) {
      connections.get(peer)?.receive(message.text());
    },
    close(peer: WebSocketPeer) {
      connections.get(peer)?.close();

      // the engine's side holds the peer, so neither would ever be collected
      connections.delete(peer);
    },
  };

  return { execute, handle, subscribe, websocketHooks };
}
