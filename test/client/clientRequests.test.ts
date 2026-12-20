import { describe, expect, mock, test } from "bun:test";
import type { IntrospectionQuery } from "graphql";
import { fromValue, makeSubject, merge } from "wonka";

// Stands in for svelte's createSubscriber: the first read starts the subscription right away
// (as an effect reading the result would), and every update() call is counted.
let updates = 0;
mock.module("svelte/reactivity", () => ({
  createSubscriber: (start: (update: () => void) => () => void) => {
    let started = false;
    return () => {
      if (started) return;
      started = true;
      start(() => updates++);
    };
  },
}));

// A fresh copy: request.ts picks createSubscriber up once, when it loads, and other test files
// may have loaded it before this mock existed.
const freshCopy = "../../lib/ts/client/request.ts?requests-test";
const {
  makeGraphQLQueryRequest,
}: typeof import("../../lib/ts/client/request") = await import(freshCopy);

const itemType = {
  kind: "LIST",
  ofType: { kind: "OBJECT", name: "Item" },
};

const schema = {
  __schema: {
    queryType: { name: "Query" },
    mutationType: null,
    subscriptionType: { name: "Subscription" },
    types: [
      { kind: "SCALAR", name: "ID" },
      { kind: "SCALAR", name: "String" },
      {
        kind: "OBJECT",
        name: "Item",
        fields: [
          { name: "id", args: [], type: { kind: "SCALAR", name: "ID" } },
          { name: "name", args: [], type: { kind: "SCALAR", name: "String" } },
        ],
        interfaces: [],
      },
      {
        kind: "OBJECT",
        name: "Query",
        fields: [{ name: "items", args: [], type: itemType }],
        interfaces: [],
      },
      {
        kind: "OBJECT",
        name: "Subscription",
        fields: [{ name: "items", args: [], type: itemType }],
        interfaces: [],
      },
    ],
    directives: [],
  } as any,
} as IntrospectionQuery;

const tick = () => new Promise((r) => setTimeout(r, 0));

type Call = {
  kind: "query" | "subscription";
  context?: Record<string, unknown>;
};

const first = { data: { items: [{ id: "1", name: "a" }] } };

/**
 * A client recording what it is asked to run. Queries answer with `items`; subscriptions, like a
 * query's twin, send that first and then what `updates` pushes.
 */
function recordingClient(updates = makeSubject<any>().source) {
  const calls: Call[] = [];
  const client = {
    query: (_q: string, _v: unknown, context?: Record<string, unknown>) => {
      calls.push({ kind: "query", context });
      return fromValue(first);
    },
    subscription: () => {
      calls.push({ kind: "subscription" });
      return merge([fromValue(first), updates]);
    },
  } as any;
  return { client, calls };
}

function request(
  client: any,
  operationVerb: "query" | "subscription",
  onError?: (error: any) => void,
) {
  return makeGraphQLQueryRequest({
    queryName: "items",
    schema,
    input: { id: true, name: true },
    client,
    operationVerb,
    onError,
  }) as Promise<any>;
}

/** A client whose subscriptions answer only when told to, counting how many it was asked for. */
function pendingClient() {
  const answers = makeSubject<any>();
  let subscriptions = 0;
  const client = {
    subscription: () => {
      subscriptions++;
      return answers.source;
    },
  } as any;
  return { client, answer: answers.next, subscriptions: () => subscriptions };
}

describe("the requests behind a result", () => {
  test("a subscription asks no query: its first event answers the promise", async () => {
    const { client, calls } = recordingClient();
    const result = await request(client, "subscription");
    expect(result[0].name).toBe("a");
    await tick();

    expect(calls.every((call) => call.kind === "subscription")).toBe(true);
  });

  test("a restarted query keeps the client's policy, its only way to refresh", async () => {
    const { client, calls } = recordingClient();
    const result = await request(client, "query");
    expect(result[0].name).toBe("a");
    await tick();

    expect(calls.every((call) => call.kind === "query")).toBe(true);
    expect(calls.every((call) => call.context === undefined)).toBe(true);
  });

  test("a failed update keeps the last data rather than throwing into the transport", async () => {
    const subject = makeSubject<any>();
    const { client } = recordingClient(subject.source);
    const result = await request(client, "subscription");
    expect(result[0].name).toBe("a");
    await tick();

    expect(() =>
      subject.next({ error: new Error("Server responded with 502") }),
    ).not.toThrow();
    await tick();
    expect(result[0].name).toBe("a");

    subject.next({ data: { items: [{ id: "1", name: "b" }] } });
    await tick();
    expect(result[0].name).toBe("b");
  });

  test("the first result's error still rejects", async () => {
    const client = {
      subscription: () => fromValue({ error: new Error("nope") }),
    } as any;
    await expect(request(client, "subscription")).rejects.toThrow("nope");
  });

  test("subscribing before the first result joins its request rather than asking again", async () => {
    const { client, answer, subscriptions } = pendingClient();
    const result = request(client, "subscription");
    const seen: string[] = [];
    (result as any).subscribe((items: any) => seen.push(items?.[0]?.name));
    await tick();
    answer({ data: { items: [{ id: "1", name: "a" }] } });
    expect((await result)[0].name).toBe("a");
    await tick();

    expect(subscriptions()).toBe(1);
    expect(seen).toContain("a");
  });

  test("subscribe answers the unsubscribe function, which also carries it as unsubscribe", async () => {
    const subject = makeSubject<any>();
    const { client } = recordingClient(subject.source);
    const result = await request(client, "subscription");
    const seen: string[] = [];
    const unsubscribe = result.subscribe((items: any) =>
      seen.push(items?.[0]?.name),
    );
    expect(typeof unsubscribe).toBe("function");
    expect(unsubscribe.unsubscribe).toBe(unsubscribe);

    // an update replaces the data underneath; the result keeps its subscribe
    subject.next({ data: { items: [{ id: "1", name: "c" }] } });
    await tick();
    expect(result[0].name).toBe("c");
    expect(typeof result.subscribe).toBe("function");

    unsubscribe();
    subject.next({ data: { items: [{ id: "1", name: "b" }] } });
    await tick();
    expect(seen).not.toContain("b");
  });

  test("a failed update reaches onError", async () => {
    const subject = makeSubject<any>();
    const { client } = recordingClient(subject.source);
    const errors: unknown[] = [];
    const result = await request(client, "subscription", (error) =>
      errors.push(error),
    );
    result.subscribe(() => {});
    await tick();

    const failure = new Error("Server responded with 502");
    subject.next({ error: failure });
    await tick();
    expect(errors).toEqual([failure]);
    expect(result[0].name).toBe("a");
  });
});
