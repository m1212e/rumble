// How `client.subscribe` passes the exchanges of an app's urql client: as the
// query of the same name, which the cache keeps and others may answer.

import { afterEach, describe, expect, test } from "bun:test";
import {
  Client,
  CombinedError,
  type Exchange,
  type Operation,
  type OperationResult,
} from "@urql/core";
import { cacheExchange, offlineExchange } from "@urql/exchange-graphcache";
import { buildSchema, GraphQLError, introspectionFromSchema } from "graphql";
import { filter, makeSubject, map, merge, onPush, pipe } from "wonka";
import {
  makeMutation,
  makeQuery,
  makeSubscription,
  rumbleExchange,
} from "../../lib/ts/client";

const schema = introspectionFromSchema(
  buildSchema(`
    type Note { id: ID! title: String }
    type Query { notes: [Note!]! }
    type Mutation { rename(title: String!): Note }
    type Subscription { notes: [Note!]! }
  `),
);

const note = (title: string) => ({ __typename: "Note", id: "1", title });
const selection = { id: true, title: true };
const until = async (check: () => boolean) => {
  const deadline = Date.now() + 4000;
  while (!check()) {
    if (Date.now() > deadline) {
      throw new Error(`not in time: ${check}`);
    }

    await new Promise((done) => setTimeout(done, 5));
  }
};

/**
 * A client whose API the test plays, with `above` in the place of the cache.
 */
function setup(...above: Exchange[]) {
  const sent: Operation[] = [];
  const answers = makeSubject<OperationResult>();
  const api: Exchange = () => (operations) =>
    merge([
      pipe(
        operations,
        onPush((op) => sent.push(op)),
        filter(() => false),
      ) as any,
      answers.source,
    ]);

  const urqlClient = new Client({
    url: "http://api.test",
    requestPolicy: "cache-and-network",
    exchanges: [...above, rumbleExchange, api],
  });

  const of = (kind: string) => sent.filter((op) => op.kind === kind);

  /**
   * Answers the last request of a kind.
   */
  const answer = (kind: string, result: Partial<OperationResult>) => {
    const operation = of(kind).at(-1)!;
    answers.next({
      stale: false,
      hasNext: kind === "subscription" && !result.error,
      operation,
      ...result,
    } as OperationResult);
  };

  const titles: string[] = [];
  const config = { urqlClient, schema };
  const live = makeSubscription<any>(config);
  const listen = () =>
    live.notes(selection).subscribe((notes: any) => {
      titles.push(notes[0]?.title);
    });

  return {
    of,
    answer,
    listen,
    titles,
    live,
    query: makeQuery<any>(config),
    mutate: makeMutation<any>(config),
  };
}

const cache = () => cacheExchange({ schema });
const lost = () =>
  new CombinedError({ networkError: new Error("Failed to fetch") });

/**
 * An offline cache that starts with what `stored` left in it.
 */
const offlineCache = (stored: Record<string, any> = {}) =>
  offlineExchange({
    schema,
    storage: {
      readData: async () => ({ ...stored }),
      writeData: async (delta) => void Object.assign(stored, delta),
      readMetadata: async () => [],
      writeMetadata: () => {},
      onOnline: () => {},
    },
  });

describe("the cache", () => {
  test("keeps a live result as the query's, and one request does", async () => {
    const { live, query, of, answer } = setup(cache());
    const first = live.notes(selection);
    await until(() => of("subscription").length === 1);
    answer("subscription", { data: { notes: [note("one")] } });
    expect((await first)[0].title).toBe("one");
    expect(of("query")).toEqual([]);

    const seen: string[] = [];
    const stop = query
      .notes(selection)
      .subscribe((notes: any) => seen.push(notes[0].title));
    expect(seen).toEqual(["one"]);
    stop();
  });

  test("passes on every change of a row, whoever makes it", async () => {
    const { listen, titles, mutate, of, answer } = setup(cache());
    const stop = listen();
    answer("subscription", { data: { notes: [note("one")] } });

    for (const title of ["two", "three"]) {
      const renamed = mutate.rename({ __args: { title }, ...selection });
      await until(() => of("mutation").length > 0);
      answer("mutation", { data: { rename: note(title) } });
      await renamed;
      await until(() => titles.includes(title));
    }

    answer("subscription", { data: { notes: [note("four")] } });
    expect(titles).toEqual(["one", "two", "three", "four"]);
    expect(of("subscription")).toHaveLength(1);
    stop();
  });
});

test("an exchange that answers queries answers live ones", async () => {
  const render: Exchange = () => (operations) =>
    pipe(
      operations,
      filter((op) => op.kind === "query"),
      map((operation) => ({
        operation,
        data: { notes: [note("rendered")] },
        stale: false,
        hasNext: false,
      })),
    );

  const { live, of } = setup(render);
  expect((await live.notes(selection))[0].title).toBe("rendered");
  expect(of("subscription")).toEqual([]);
});

test("the last subscriber's leaving ends the request, a second one shares it", async () => {
  const { listen, titles, of, answer } = setup(cache());
  const stops = [listen(), listen()];
  answer("subscription", { data: { notes: [note("one")] } });
  expect(titles).toEqual(["one", "one"]);
  expect(of("subscription")).toHaveLength(1);

  const isEnded = () =>
    of("teardown").some(({ key }) => key === of("subscription")[0]!.key);

  stops[0]!();
  expect(isEnded()).toBe(false);
  stops[1]!();
  await until(isEnded);
});

test("a refusal ends it, and the next one asks again", async () => {
  const { live, of, answer } = setup(cache());
  const refused = live.notes(selection);
  answer("subscription", {
    error: new CombinedError({
      graphQLErrors: [
        new GraphQLError("no", { extensions: { code: "FORBIDDEN" } }),
      ],
    }),
  });

  await expect(refused).rejects.toThrow("no");
  const next = live.notes(selection);
  await until(() => of("subscription").length === 2);
  answer("subscription", { data: { notes: [note("allowed")] } });
  expect((await next)[0].title).toBe("allowed");
});

describe("without a connection", () => {
  const online = Object.getOwnPropertyDescriptor(navigator, "onLine");
  const setOnline = (value: boolean) =>
    Object.defineProperty(navigator, "onLine", { value, configurable: true });

  afterEach(() => {
    delete (navigator as any).onLine;
    if (online) {
      Object.defineProperty(navigator, "onLine", online);
    }
  });

  const visited = async () => {
    const page = setup(offlineCache());
    // the cache read its storage
    await new Promise((done) => setTimeout(done, 5));
    const first = page.live.notes(selection);
    await until(() => page.of("subscription").length === 1);
    page.answer("subscription", { data: { notes: [note("kept")] } });
    await first;
    await until(() => page.of("teardown").length > 0);
    return page;
  };

  test("the offline cache answers when the request fails", async () => {
    const { live, of, answer } = await visited();
    const again = live.notes(selection);
    await until(() => of("subscription").length === 2);
    answer("subscription", { error: lost() });
    expect((await again)[0].title).toBe("kept");
  });

  test.each([
    ["the browser knows", false],
    ["only the silence tells", true],
  ])("it answers when a WebSocket stays silent (%s)", async (_, isOnline) => {
    const { listen, titles, live, of, answer } = await visited();
    setOnline(isOnline);
    const again = live.notes(selection);
    const stop = listen();
    await until(() => of("query").length === 1);
    answer("query", { error: lost() });
    expect((await again)[0].title).toBe("kept");

    // the connection is back
    answer("subscription", { data: { notes: [note("current")] } });
    await until(() => titles.includes("current"));
    expect(of("query")).toHaveLength(1);
    stop();
  });

  test.each([
    ["live, the browser knows", "live", false],
    ["live, only the silence tells", "live", true],
    ["plain, the browser knows", "query", false],
  ] as const)(
    "the cache answers when nothing else does (%s)",
    async (_, verb, isOnline) => {
      const page = await visited();
      setOnline(isOnline);
      expect((await page[verb].notes(selection))[0].title).toBe("kept");
      // nobody waits any more
      await until(() => page.of("teardown").length > 1);
    },
  );

  test("a plain query waits for a slow API", async () => {
    const { query, of, answer } = await visited();
    const slow = query.notes(selection);
    await new Promise((done) => setTimeout(done, 2200));
    answer("query", { data: { notes: [note("current")] } });
    expect((await slow)[0].title).toBe("current");
    expect(of("query")).toHaveLength(1);
  });

  test("a live query that never had a result starts once there is one", async () => {
    const { listen, titles, of, answer } = setup(cache());
    const stop = listen();
    answer("subscription", { error: lost() });
    await until(() => of("subscription").length === 2);
    answer("subscription", { data: { notes: [note("at last")] } });
    expect(titles).toEqual(["at last"]);
    stop();
  });
});
