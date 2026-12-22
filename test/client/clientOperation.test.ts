// What the client sends (operation text, variables, argument checks) and how it hands results
// out: scalar results, forced reactivity, mutations, and the date exchange.
import { describe, expect, test } from "bun:test";
import type { Exchange } from "@urql/core";
import { buildSchema, introspectionFromSchema } from "graphql";
import {
  fromArray,
  fromValue,
  lazy,
  makeSubject,
  never,
  pipe,
  toArray,
} from "wonka";
import { nativeDateExchange } from "../../lib/ts/client";
import {
  makeGraphQLMutationRequest,
  makeGraphQLQueryRequest,
} from "../../lib/ts/client/request";

const schema = introspectionFromSchema(
  buildSchema(/* GraphQL */ `
    scalar Date
    scalar DateTime
    scalar JSON

    type Item {
      id: ID
      name: String
      tags(limit: Int): [String]
      children(limit: Int): [Item]
    }

    type Query {
      items(limit: Int): [Item]
      count(limit: Int): Int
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

/** A client recording what it is sent; it answers with `answer`, or never. */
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

/** The operation without its layout. */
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

    // the innermost are named first
    expect(squash(operationString)).toBe(
      squash(
        "query ItemsQuery($limit: Int, $limit1: Int, $limit2: Int) { items(limit: $limit2) { id children(limit: $limit) { name children(limit: $limit1) { id } } } }",
      ),
    );

    expect(variables).toEqual({ limit: 2, limit1: 3, limit2: 1 });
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
  // BUG: lib/ts/client/request.ts:403-430 gives the mutation's promise and its observable a request
  // each. urql runs an operation when its source starts, so subscribing to a mutation's result
  // (e.g. as a Svelte store) sends the mutation a second time.
  test.failing("subscribing to a mutation's result does not send it again", async () => {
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

describe("nativeDateExchange", () => {
  /** Runs results through the exchange as urql would. */
  const exchange = async (results: any[]) =>
    pipe(
      (nativeDateExchange as Exchange)({
        client: {} as any,
        forward: () => fromArray(results) as any,
        dispatchDebug: () => {},
      })(never as any),
      toArray,
    );

  test("ISO dates and timestamps become Dates, at any depth", async () => {
    const [result] = await exchange([
      {
        data: {
          day: "2024-03-01",
          at: "2024-03-01T12:30:00.000Z",
          offset: "2024-03-01T12:30:00+02:00",
          list: [{ when: "2024-03-01 12:30:00Z" }],
        },
      },
    ]);

    expect(result.data.day).toEqual(new Date("2024-03-01"));
    expect(result.data.at).toEqual(new Date("2024-03-01T12:30:00.000Z"));
    expect(result.data.offset).toEqual(new Date("2024-03-01T10:30:00.000Z"));

    expect(result.data.list[0].when).toEqual(
      new Date("2024-03-01T12:30:00.000Z"),
    );
  });

  test("other values, and strings only shaped like dates, stay as they are", async () => {
    const [result] = await exchange([
      {
        data: {
          name: "2024",
          number: 20240301,
          impossible: "2024-13-45",
          sentence: "on 2024-03-01",
          none: null,
        },
      },
    ]);

    expect(result.data).toEqual({
      name: "2024",
      number: 20240301,
      impossible: "2024-13-45",
      sentence: "on 2024-03-01",
      none: null,
    });
  });
});
