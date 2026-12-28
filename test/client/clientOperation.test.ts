// What the client sends (operation text, variables, argument checks) and how it hands results
// out: scalar results, forced reactivity, mutations, dates and expired subscriptions.
import { describe, expect, test } from "bun:test";
import { buildSchema, introspectionFromSchema } from "graphql";
import { fromValue, lazy, makeSubject, never } from "wonka";
import {
  makeGraphQLMutationRequest,
  makeGraphQLQueryRequest,
} from "../../lib/ts/client/request";

const schema = introspectionFromSchema(
  buildSchema(/* GraphQL */ `
    scalar BigInt
    scalar Date
    scalar DateTime
    scalar JSON

    type Item {
      id: ID
      name: String
      tags(limit: Int): [String]
      at: DateTime
      days: [[Date]]
      data: JSON
      children(limit: Int): [Item]
    }

    input ItemOrder {
      name: String
      at: String
      THEN: ItemOrder
    }

    type Query {
      items(limit: Int): [Item]
      sorted(orderBy: ItemOrder): Int
      count(limit: Int): Int
      itemCount: Int
      now: DateTime
      big(value: BigInt): BigInt
      since(day: Date, at: DateTime, days: [Date!], limit: Int): Int
    }

    type Mutation {
      rename(id: ID!, name: String!): Item
    }

    type Subscription {
      items(limit: Int): [Item]
    }
  `),
);

const tick = () => new Promise((r) => setTimeout(r, 0));

type Sent = { operationString: string; variables: Record<string, any> };

/**
 * A client recording what it is sent; it answers with `answer`, or never.
 */
function recordingClient(answer?: () => any) {
  const sent: Sent[] = [];
  const record = (operationString: string, variables: any) => {
    sent.push({ operationString, variables });
    return answer ? answer() : never;
  };

  return {
    sent,
    client: { query: record, mutation: record, subscription: record } as any,
  };
}

/**
 * The operation without its layout.
 */
const squash = (s: string) =>
  s.replace(/\s+/g, " ").replace(/ ?([{}()]) ?/g, "$1");

function sentQuery(queryName: string, input: Record<string, any>): Sent {
  const { sent, client } = recordingClient();
  makeGraphQLQueryRequest({ queryName, input, client, schema });
  return sent[0]!;
}

describe("the operation sent", () => {
  test("arguments of nested fields get their own variables, numbered when names repeat", () => {
    const { operationString, variables } = sentQuery("items", {
      __args: { limit: 1 },
      id: true,
      children: {
        __args: { limit: 2 },
        name: true,
        children: { __args: { limit: 3 }, id: true },
      },
    });

    expect(squash(operationString)).toBe(
      squash(
        "query ItemsQuery($limit: Int, $limit1: Int, $limit2: Int) { items(limit: $limit) { id children(limit: $limit1) { name children(limit: $limit2) { id } } } }",
      ),
    );

    expect(variables).toEqual({ limit: 1, limit1: 2, limit2: 3 });
  });

  test("a scalar field with arguments takes them without a selection", () => {
    const { operationString, variables } = sentQuery("items", {
      tags: { __args: { limit: 5 } },
      name: false,
    });

    expect(squash(operationString)).toBe(
      squash("query ItemsQuery($limit: Int) { items { tags(limit: $limit) } }"),
    );

    expect(variables).toEqual({ limit: 5 });
  });

  test("a scalar query sends no selection", () => {
    const { operationString } = sentQuery("count", { __args: { limit: 2 } });
    expect(squash(operationString)).toBe(
      squash("query CountQuery($limit: Int) { count(limit: $limit) }"),
    );
  });

  test("a name of several words keeps its capitals", () => {
    const { operationString } = sentQuery("itemCount", {});
    expect(squash(operationString)).toBe(
      squash("query ItemCountQuery { itemCount }"),
    );
  });

  test("a subscription is named after its field too", () => {
    const { sent, client } = recordingClient();
    makeGraphQLQueryRequest({
      queryName: "items",
      input: { id: true },
      client,
      schema,
      operationVerb: "subscription",
    });

    expect(squash(sent[0]!.operationString)).toBe(
      squash("subscription ItemsSubscription { items { id } }"),
    );
  });

  test("an argument the field does not have is refused", () => {
    expect(() =>
      sentQuery("items", { __args: { first: 1 }, id: true }),
    ).toThrow('Argument first not found in field args list ["limit"]');
  });

  test("dates are sent as the scalar of their argument", () => {
    const day = new Date("2024-03-01T12:30:00.000Z");
    const { variables } = sentQuery("since", {
      __args: { day, at: day, days: [day] },
    });

    expect(variables).toEqual({
      day: "2024-03-01",
      at: "2024-03-01T12:30:00.000Z",
      days: ["2024-03-01"],
    });
  });

  test("a date for an argument of another type is refused", () => {
    expect(() => sentQuery("since", { __args: { limit: new Date() } })).toThrow(
      "Unrecognized date type Int, expected Date or DateTime",
    );
  });

  test("bigints are sent as numbers, and as text where those would round", () => {
    const sent = (value: bigint) =>
      sentQuery("big", { __args: { value } }).variables.value;

    expect(sent(12n)).toBe(12);
    expect(sent(2n ** 60n)).toBe("1152921504606846976");
  });

  test("an order by several fields is sent with one of them per level", () => {
    const sent = (orderBy: object) =>
      sentQuery("sorted", { __args: { orderBy } }).variables.orderBy;

    const order = { name: "asc", THEN: { at: "desc" } };
    expect(sent({ name: "asc", at: "desc" })).toEqual(order);
    expect(sent({ name: "asc", at: undefined })).toEqual({ name: "asc" });

    // one that says what comes next itself
    expect(sent(order)).toEqual(order);
    expect(sent({ THEN: { at: "desc" }, name: "asc" })).toEqual(order);
    expect(sent({})).toEqual({});
  });

  test("a field that an input type does not have is refused", () => {
    expect(() =>
      sentQuery("sorted", { __args: { orderBy: { nam: "asc" } } }),
    ).toThrow("ItemOrder has no field nam, only name, at, THEN");
  });

  test("the name of a type can be asked for", () => {
    const { operationString } = sentQuery("items", { __typename: true });
    expect(squash(operationString)).toBe(
      squash("query ItemsQuery { items { __typename } }"),
    );
  });

  test("a field the API does not have is refused", () => {
    expect(() => sentQuery("nope", {})).toThrow("The API has no query nope");
  });

  test("symbols and functions cannot be sent", () => {
    expect(() =>
      sentQuery("since", { __args: { limit: Symbol("x") } }),
    ).toThrow("Cannot stringify a symbol to send as gql arg");

    expect(() => sentQuery("since", { __args: { limit: () => 1 } })).toThrow(
      "Cannot stringify a function to send as gql arg",
    );
  });
});

describe("results", () => {
  test("a scalar result resolves to the value itself, and so does its observable", async () => {
    const subject = makeSubject<any>();
    const { client } = recordingClient(() => subject.source);
    const result: any = makeGraphQLQueryRequest({
      queryName: "count",
      client,
      schema,
    });

    const seen: unknown[] = [];
    result.subscribe((v: unknown) => seen.push(v));
    subject.next({ data: { count: 3 } });
    expect(await result).toBe(3);
    subject.next({ data: { count: 4 } });
    await tick();
    expect(seen).toEqual([3, 4]);
  });

  // the API sends an integer as text when a number would be rounded
  test.each([
    [12, 12],
    ["9007199254740993", 9007199254740993n],
    [null, null],
  ])("a BigInt sent as %p reads as %p", async (sent, read) => {
    const { client } = recordingClient(() =>
      fromValue({ data: { big: sent } }),
    );
    const request = makeGraphQLQueryRequest({
      queryName: "big",
      client,
      schema,
    });
    expect(await request).toBe(read as any);
  });

  test("a null result resolves to null", async () => {
    const { client } = recordingClient(() =>
      fromValue({ data: { items: null } }),
    );

    expect(
      await makeGraphQLQueryRequest({
        queryName: "items",
        input: { id: true },
        client,
        schema,
      }),
    ).toBeNull();
  });

  test("forceReactivity resolves to the observable rather than the data", async () => {
    const subject = makeSubject<any>();
    const { client } = recordingClient(() => subject.source);
    const promise: any = makeGraphQLQueryRequest({
      queryName: "items",
      input: { id: true },
      client,
      schema,
      operationVerb: "subscription",
      forceReactivity: true,
    });

    subject.next({ data: { items: [{ id: "1" }] } });

    const result = await promise;
    expect(Array.isArray(result)).toBe(false);
    expect(typeof result.subscribe).toBe("function");

    const seen: unknown[] = [];
    const stop = result.subscribe((v: any) => seen.push(v?.[0]?.id));
    subject.next({ data: { items: [{ id: "2" }] } });
    await tick();
    expect(seen.at(-1)).toBe("2");
    stop();
  });
});

describe("mutations", () => {
  const rename = (client: any) =>
    makeGraphQLMutationRequest({
      mutationName: "rename",
      input: { __args: { id: "1", name: "b" }, id: true, name: true },
      client,
      schema,
    }) as any;

  test("send their arguments and resolve to the mutation's result", async () => {
    const { client, sent } = recordingClient(() =>
      fromValue({ data: { rename: { id: "1", name: "b" } } }),
    );

    expect(await rename(client)).toEqual({ id: "1", name: "b" });

    expect(squash(sent[0]!.operationString)).toBe(
      squash(
        "mutation RenameMutation($id: ID!, $name: String!) { rename(id: $id, name: $name) { id name } }",
      ),
    );

    expect(sent[0]!.variables).toEqual({ id: "1", name: "b" });
  });

  test("an error result rejects", async () => {
    const failure = new Error("not allowed");
    const { client } = recordingClient(() => fromValue({ error: failure }));
    await expect(rename(client)).rejects.toBe(failure);
  });

  test("their observable hands out the mutation's data", async () => {
    const { client } = recordingClient(() =>
      fromValue({ data: { rename: { id: "1", name: "c" } } }),
    );

    const result = rename(client);
    const seen: unknown[] = [];
    result.subscribe((v: unknown) => seen.push(v));
    await result;
    expect(seen).toEqual([{ id: "1", name: "c" }]);
  });
});

describe("mutations run once", () => {
  test("subscribing to a mutation's result does not send it again", async () => {
    let runs = 0;
    const client = {
      mutation: () =>
        lazy(() => {
          runs++;
          return fromValue({ data: { rename: { id: "1", name: "b" } } });
        }),
    } as any;

    const result: any = makeGraphQLMutationRequest({
      mutationName: "rename",
      input: { __args: { id: "1", name: "b" }, id: true },
      client,
      schema,
    });

    await result;

    const stop = result.subscribe(() => {});
    await tick();
    stop();
    expect(runs).toBe(1);
  });
});

describe("dates", () => {
  const ask = (queryName: string, data: unknown, input?: object) => {
    const { client } = recordingClient(() =>
      fromValue({ data: { [queryName]: data } }),
    );

    return makeGraphQLQueryRequest({ queryName, input, client, schema });
  };

  test("only values of the date scalars become Dates", async () => {
    const answer = [
      {
        name: "2024-03-01",
        tags: ["2024-03-01"],
        data: { day: "2024-03-01" },
        at: "2024-03-01T12:30:00+02:00",
        days: [["2024-03-01", null], null],
        children: [{ at: null }, null],
      },
    ];

    const before = structuredClone(answer);
    const [item] = await ask("items", answer, {
      name: true,
      tags: true,
      data: true,
      at: true,
      days: true,
      children: { at: true },
    });

    expect(item).toEqual({
      name: "2024-03-01",
      tags: ["2024-03-01"],
      data: { day: "2024-03-01" },
      at: new Date("2024-03-01T10:30:00.000Z"),
      days: [[new Date("2024-03-01"), null], null],
      children: [{ at: null }, null],
    });

    // the answer belongs to urql's cache
    expect(answer).toEqual(before);
  });

  test("a query of a date resolves to it", async () => {
    const now = await ask("now", "2024-03-01T12:30:00.000Z");
    expect(now).toEqual(new Date("2024-03-01T12:30:00.000Z"));
    expect(await ask("now", null)).toBeNull();
  });
});

describe("a subscription the server ends for its age", () => {
  const expired = {
    error: {
      graphQLErrors: [{ extensions: { code: "SUBSCRIPTION_EXPIRED" } }],
    },
  };

  const start = () => {
    const runs: ReturnType<typeof makeSubject<any>>[] = [];
    const errors: unknown[] = [];
    const seen: unknown[] = [];
    const client = {
      subscription: () => {
        const run = makeSubject<any>();
        runs.push(run);
        return run.source;
      },
    } as any;

    const result: any = makeGraphQLQueryRequest({
      queryName: "items",
      input: { id: true },
      operationVerb: "subscription",
      onError: (error) => errors.push(error),
      client,
      schema,
    });

    const stop = result.subscribe((v: any) => seen.push(v?.[0]?.id));
    return { runs, errors, seen, stop };
  };

  test("runs again, unnoticed", async () => {
    const { runs, errors, seen, stop } = start();
    runs[0]!.next({ data: { items: [{ id: "1" }] } });
    runs[0]!.next(expired);
    runs[0]!.complete();
    await tick();
    await tick();

    expect(runs).toHaveLength(2);
    runs[1]!.next({ data: { items: [{ id: "1" }] } });
    runs[1]!.next({ data: { items: [{ id: "2" }] } });
    expect(seen).toEqual(["1", "2"]);
    expect(errors).toEqual([]);
    stop();
  });

  test("stays ended when nobody listens any more", async () => {
    const { runs, stop } = start();
    runs[0]!.next({ data: { items: [{ id: "1" }] } });
    await tick();
    runs[0]!.next(expired);
    runs[0]!.complete();
    stop();
    await tick();
    await tick();
    expect(runs).toHaveLength(1);
  });

  test("stays ended when the last one leaves before its end arrives", async () => {
    const { runs, stop } = start();
    runs[0]!.next({ data: { items: [{ id: "1" }] } });
    await tick();
    runs[0]!.next(expired);
    stop();
    await tick();
    await tick();
    expect(runs).toHaveLength(1);
  });
});
