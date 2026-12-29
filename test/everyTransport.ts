// One request over each way into the API, for tests that compare them.
import type { rumble } from "../lib/ts";
import { openSocket } from "./openSocket";

type Rumble = Awaited<ReturnType<typeof rumble>>;

/**
 * A rumble instance, whatever its schema and context are.
 */
type Api = Pick<Rumble, "handle" | "websocketHooks"> & {
  execute(operation: Operation, context: any): Promise<any>;
  subscribe(
    operation: Operation,
    context: any,
  ): ReturnType<Rumble["subscribe"]>;
};

export type Operation = {
  query: string;
  variables?: Record<string, unknown>;
};

export type Result = {
  data?: any;
  errors?: { message: string; extensions?: Record<string, unknown> }[];
};

const ORIGIN = "http://localhost";
const JSON_BODY = { "content-type": "application/json" };

const answer = async (response: Promise<Response>): Promise<Result> =>
  (await response).json();

const body = (method: string, operation: Operation) =>
  new Request(`${ORIGIN}/graphql`, {
    method,
    headers: JSON_BODY,
    body: JSON.stringify(operation),
  });

/**
 * The ways that take a GraphQL query or mutation. GET and QUERY run queries only.
 */
export const GRAPHQL = {
  execute: (r: Api, operation: Operation): Promise<Result> =>
    r.execute(operation, {}),

  subscribe: async (r: Api, operation: Operation): Promise<Result> =>
    (await r.subscribe(operation, {}).next()).value,

  POST: (r: Api, operation: Operation) =>
    answer(r.handle(body("POST", operation))),

  WebSocket: (r: Api, operation: Operation) => firstMessage(r, operation),

  QUERY: (r: Api, operation: Operation) =>
    answer(r.handle(body("QUERY", operation))),

  GET: (r: Api, { query, variables }: Operation) => {
    const params = new URLSearchParams({ query });
    if (variables) {
      params.set("variables", JSON.stringify(variables));
    }

    return answer(r.handle(new Request(`${ORIGIN}/graphql?${params}`)));
  },
};

/**
 * The first event of a subscription, over each way that takes one.
 */
export const SUBSCRIPTION = {
  subscribe: async (r: Api, operation: Operation): Promise<Result> => {
    const events = r.subscribe(operation, {});
    const { value } = await events.next();
    await events.return!();
    return value;
  },

  WebSocket: (r: Api, operation: Operation) => firstMessage(r, operation),

  "server-sent events": async (
    r: Api,
    operation: Operation,
  ): Promise<Result> => {
    const response = await r.handle(
      new Request(`${ORIGIN}/graphql`, {
        method: "POST",
        headers: { ...JSON_BODY, accept: "text/event-stream" },
        body: JSON.stringify(operation),
      }),
    );

    const reader = response.body!.getReader();
    const decoder = new TextDecoder();
    let text = "";
    while (!text.includes("\n\n")) {
      const { value, done } = await reader.read();
      if (done) {
        throw new Error(`the stream ended without an event: ${text}`);
      }

      text += decoder.decode(value, { stream: true });
    }

    await reader.cancel();
    return JSON.parse(
      text.split("\n\n")[0]!.replace("event: next\ndata: ", ""),
    );
  },
};

/**
 * What a new WebSocket connection gets first for an operation.
 */
function firstMessage(r: Api, operation: Operation) {
  return new Promise<Result>((resolve, reject) => {
    const socket = openSocket(r, {
      send: (text) => {
        const message = JSON.parse(text);
        if (message.type === "next") {
          resolve(message.payload);
          socket.close();
        } else if (message.type === "error") {
          resolve({ errors: message.payload });
          socket.close();
        }
      },
      close: (code, reason) => reject(new Error(`closed: ${code} ${reason}`)),
    });

    socket.message(JSON.stringify({ type: "connection_init" }));
    socket.message(
      JSON.stringify({ type: "subscribe", id: "1", payload: operation }),
    );
  });
}

/**
 * A REST route called with its arguments in the URL. Arguments named in `path`
 * become path segments.
 */
export async function restGet(
  r: Api,
  route: string,
  args: Record<string, unknown> = {},
  path: string[] = [],
) {
  const segments = path.map(
    (name) => `/${encodeURIComponent(`${args[name]}`)}`,
  );
  const params = new URLSearchParams();
  for (const [name, value] of Object.entries(args)) {
    if (!path.includes(name)) {
      params.set(
        name,
        typeof value === "object" ? JSON.stringify(value) : `${value}`,
      );
    }
  }

  const response = await r.handle(
    new Request(`${ORIGIN}/api/${route}${segments.join("")}?${params}`),
  );

  return { status: response.status, body: (await response.json()) as any };
}

/**
 * A REST route called with its arguments as a JSON body.
 */
export async function restBody(
  r: Api,
  method: string,
  route: string,
  args: Record<string, unknown> = {},
) {
  const response = await r.handle(
    new Request(`${ORIGIN}/api/${route}`, {
      method,
      headers: JSON_BODY,
      body: JSON.stringify(args),
    }),
  );

  return { status: response.status, body: (await response.json()) as any };
}

/**
 * The result of an MCP request, or its error.
 */
export async function mcp(r: Api, method: string, params: object = {}) {
  const response = await r.handle(
    new Request(`${ORIGIN}/mcp`, {
      method: "POST",
      headers: JSON_BODY,
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
    }),
  );

  const { result, error } = (await response.json()) as any;
  return result ?? { error };
}
