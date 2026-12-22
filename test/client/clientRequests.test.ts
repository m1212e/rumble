import { beforeEach, describe, expect, mock, test } from "bun:test";
import type { IntrospectionQuery } from "graphql";
import { fromValue, lazy, make, makeSubject, merge } from "wonka";

// Stands in for svelte's createSubscriber: the first read starts the subscription right away
// (as an effect reading the result would), and every update() call is counted. With
// `inEffect` off, reads happen outside any effect and start nothing, as in Svelte.
let updates = 0;
let inEffect = true;
mock.module("svelte/reactivity", () => ({
  createSubscriber: (start: (update: () => void) => () => void) => {
    let started = false;

    return () => {
      if (started || !inEffect) {
        return;
      }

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
 * A client recording what it runs. Like urql's, its sources run their operation when they are
 * started, so every start is a request, and push their results. Queries answer with `items` and
 * stay open, as urql's do for cache updates; subscriptions, like a query's twin, send that first
 * and then what `updates` pushes.
 */
function recordingClient(updates = makeSubject<any>().source) {
  const calls: Call[] = [];
  const client = {
    query: (_q: string, _v: unknown, context?: Record<string, unknown>) =>
      make<any>((observer) => {
        calls.push({ kind: "query", context });
        observer.next(first);
        return () => {};
      }),
    subscription: () =>
      lazy(() => {
        calls.push({ kind: "subscription" });
        return merge([fromValue(first), updates]);
      }),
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
  // each test says whether reads start the (mocked) Svelte subscriber
  beforeEach(() => {
    inEffect = true;
  });

  test("a subscription asks no query: its first event answers the promise", async () => {
    const { client, calls } = recordingClient();
    const result = await request(client, "subscription");
    expect(result[0].name).toBe("a");
    await tick();

    expect(calls).toEqual([{ kind: "subscription" }]);
  });

  test("subscribing right after the await joins the running subscription", async () => {
    // only the test's own subscriber, no Svelte effect keeping the request alive
    inEffect = false;

    const subject = makeSubject<any>();
    const { client, calls } = recordingClient(subject.source);
    const result = await request(client, "subscription");
    const seen: string[] = [];
    // in the same tick as the await, before the promise lets go of its request
    const unsubscribe = result.subscribe((items: any) =>
      seen.push(items?.[0]?.name),
    );

    await tick();
    await tick();
    expect(calls).toEqual([{ kind: "subscription" }]);

    // the joined subscription still delivers: it was kept, not ended
    subject.next({ data: { items: [{ id: "1", name: "b" }] } });
    await tick();
    expect(seen).toEqual(["a", "b"]);
    expect(calls).toHaveLength(1);
    unsubscribe();
  });

  test("subscribing once the first request is let go asks again", async () => {
    // only the test's own subscriber, no Svelte effect keeping the request alive
    inEffect = false;

    const subject = makeSubject<any>();
    const { client, calls } = recordingClient(subject.source);
    const result = await request(client, "subscription");
    // the promise lets go of its request a tick after the first result
    await tick();
    await tick();

    const seen: string[] = [];
    const unsubscribe = result.subscribe((items: any) =>
      seen.push(items?.[0]?.name),
    );

    await tick();
    expect(calls).toEqual([{ kind: "subscription" }, { kind: "subscription" }]);
    expect(seen).toEqual(["a"]);
    unsubscribe();
  });

  test("a query's observable, started after the first result, asks again with the client's policy", async () => {
    // only the test's own subscriber, no Svelte effect keeping the request alive
    inEffect = false;

    const { client, calls } = recordingClient();
    const result = await request(client, "query");
    await tick();
    expect(calls).toEqual([{ kind: "query", context: undefined }]);

    // the first query is done: the observable's start is a refresh, its only way to get one
    const seen: string[] = [];
    const unsubscribe = result.subscribe((items: any) =>
      seen.push(items?.[0]?.name),
    );

    await tick();

    // a plain query again: no request policy forced over the client's
    expect(calls).toEqual([
      { kind: "query", context: undefined },
      { kind: "query", context: undefined },
    ]);

    expect(seen).toEqual(["a"]);
    unsubscribe();
  });

  // BUG: lib/ts/client/request.ts:89-113 (shareLatest) and :285-291 build on wonka's `share`,
  // which keeps a downstream pull marked as pending when its last sink leaves. A later subscriber
  // restarts the pipeline, but its pull is swallowed, so the merged sources never start: a result
  // subscribed again after every subscriber left (a Svelte component mounted again, a store
  // subscribed anew) asks nothing and receives nothing.
  test.failing("a result subscribed again after everyone left asks again and gets data", async () => {
    inEffect = false;

    const { client, calls } = recordingClient();
    const result = await request(client, "query");
    const seen: string[] = [];
    const first = result.subscribe((items: any) => seen.push(items?.[0]?.name));
    await tick();
    first();
    expect(calls).toHaveLength(2);

    const again = result.subscribe((items: any) => seen.push(items?.[0]?.name));
    await tick();
    again();
    expect(calls).toHaveLength(3);
    expect(seen).toEqual(["a", "a"]);
  });

  // BUG: lib/ts/client/request.ts:364 pushes the first result into the observable's sources after
  // the refreshing request. A client answering at once (a cache hit, e.g. graphcache updated by a
  // mutation since) delivers the fresh data first, and the old first result then overwrites it.
  test.failing("a refresh answered at once is not overwritten by the older first result", async () => {
    inEffect = false;

    let answers = 0;
    const client = {
      query: () =>
        make<any>((observer) => {
          answers++;

          observer.next({
            data: { items: [{ id: "1", name: answers === 1 ? "old" : "new" }] },
          });

          return () => {};
        }),
    } as any;

    const result = await request(client, "query");
    const seen: string[] = [];
    const unsubscribe = result.subscribe((items: any) =>
      seen.push(items?.[0]?.name),
    );

    await tick();
    expect(answers).toBe(2);
    expect(seen.at(-1)).toBe("new");
    expect(result[0].name).toBe("new");
    unsubscribe();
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
