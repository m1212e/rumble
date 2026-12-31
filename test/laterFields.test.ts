// Fields of an `objectType` whose value is a function: only called when a
// client requests the field.
import { beforeEach, describe, expect, test } from "bun:test";
import { RumbleError, rumble, scalar } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

describe("functions as fields of an objectType", async () => {
  const { db } = await makeSeededDBInstanceForTest();
  const reported: string[] = [];
  const r = await rumble({
    db,
    rest: true,
    onError: (error) => reported.push(error),
  });
  r.abilities.users.allow("read");

  const Euros = scalar("Euros", {
    parse: (value) => value as number,
    serialize: (cents) => cents / 100,
  });

  const Letter = r.objectType("Letter", {
    fields: { to: "String", price: Euros },
  });

  const Statistics = r.objectType("Statistics", {
    fields: {
      total: "Int",
      postal: { type: "Int", nullable: true },
      letter: { type: Letter, nullable: true },
      letters: { type: [Letter], nullable: true },
      users: { type: "Int", nullable: true },
      big: { type: "BigInt", nullable: true },
      toString: { type: "String", nullable: true },
    },
  });

  const calls: string[] = [];
  const called = <T>(name: string, value: T) => {
    calls.push(name);
    return value;
  };

  beforeEach(() => {
    calls.length = 0;
    reported.length = 0;
  });

  r.queryField("statistics", {
    type: Statistics,
    resolve: ({ guarded }) => ({
      total: () => called("total", 42),
      postal: async () => called("postal", 7),
      letter: () => ({
        to: () => called("letter.to", "Ada"),
        price: () => called("letter.price", 150),
      }),
      letters: async () => [
        { to: "Ada", price: () => called("0.price", 100) },
        { to: () => called("1.to", "Bob"), price: 250 },
      ],
      users: async () =>
        called("users", (await guarded.users.findMany()).length),
      big: 5n,
    }),
  });

  const run = (query: string, on: { execute: any } = r) =>
    on.execute({ query }, {}) as Promise<any>;

  test("run only for the fields a client requests", async () => {
    expect(await run("{ statistics { total } }")).toEqual({
      data: { statistics: { total: 42 } },
    });
    expect(calls).toEqual(["total"]);
  });

  test("are left out by @skip and found in fragments and under aliases", async () => {
    const { data } = await run(`
      { statistics { total @skip(if: true) ...Rest } }
      fragment Rest on Statistics { post: postal big }
    `);

    expect(data.statistics).toEqual({ post: 7, big: 5 });
    expect(calls).toEqual(["postal"]);
  });

  test("work in nested objects and lists, also for scalars with serialize", async () => {
    const { data } = await run(
      "{ statistics { letter { price } letters { to price } } }",
    );

    expect(data.statistics).toEqual({
      letter: { price: 1.5 },
      letters: [
        { to: "Ada", price: 1 },
        { to: "Bob", price: 2.5 },
      ],
    });
    expect(calls.toSorted()).toEqual(["0.price", "1.to", "letter.price"]);
  });

  test("read through the abilities of the caller", async () => {
    const { data } = await run("{ statistics { users } }");
    expect(data.statistics.users).toBeGreaterThan(0);
  });

  test("give their values over REST, which selects the fields itself", async () => {
    const response = await r.handle(
      new Request("http://localhost/api/statistics"),
    );

    expect(await response.json()).toMatchObject({
      total: 42,
      postal: 7,
      letter: { to: "Ada", price: 1.5 },
      letters: [
        { to: "Ada", price: 1 },
        { to: "Bob", price: 2.5 },
      ],
    });
  });

  test("a function every object has is no value", async () => {
    const { data } = await run("{ statistics { toString total } }");
    expect(data.statistics).toEqual({ toString: null, total: 42 });
  });

  test("a failed one only fails its field", async () => {
    const own = await rumble({ db, onError: (e) => reported.push(e) });
    const Report = own.objectType("Report", {
      fields: {
        fine: "Int",
        refused: { type: "Int", nullable: true },
        broken: { type: "Int", nullable: true },
        wrong: { type: "Int", nullable: true },
      },
    });

    own.queryField("report", {
      type: Report,
      resolve: () => ({
        fine: 1,
        refused: () => {
          throw new RumbleError("Not today");
        },
        broken: async () => {
          throw new Error("secret");
        },
        wrong: () => "text" as any,
      }),
    });

    const { data, errors } = await run(
      "{ report { fine refused broken wrong } }",
      own,
    );

    expect(data.report).toEqual({
      fine: 1,
      refused: null,
      broken: null,
      wrong: null,
    });

    const messages = errors.map((e: any) => [e.path.join("."), e.message]);
    expect(messages.toSorted()).toEqual([
      ["report.broken", "Unexpected error."],
      ["report.refused", "Not today"],
      ["report.wrong", "Unexpected error."],
    ]);
    expect(reported.join("\n")).toContain("secret");

    // nobody asked for the ones that fail
    expect((await run("{ report { fine } }", own)).errors).toBeUndefined();
  });

  test("are methods of their object", async () => {
    const own = await rumble({ db });
    const Circle = own.objectType("Circle", {
      fields: { radius: "Int", area: "Int" },
    });

    class Round {
      constructor(readonly radius: number) {}
      area() {
        return 3 * this.radius ** 2;
      }
    }

    own.queryField("circles", {
      type: [Circle],
      resolve: () => [new Round(1), new Round(2)],
    });

    const { data } = await run("{ circles { area } }", own);
    expect(data.circles).toEqual([{ area: 3 }, { area: 12 }]);
  });

  test("work in mutations, fields of tables and events", async () => {
    const own = await rumble({ db });
    own.abilities.users.allow("read");
    const Counted = own.objectType("Counted", {
      fields: { a: "Int", b: "Int" },
    });

    const counted = (name: string) => ({
      a: async () => called(`${name}.a`, 1),
      b: () => called(`${name}.b`, 2),
    });

    own.implementObject({
      table: "users",
      fields: (t) => ({
        counted: t.field({ type: Counted, resolve: () => counted("user") }),
      }),
    });
    own.implementQuery({ table: "users" });
    own.mutationField("count", {
      type: Counted,
      resolve: () => counted("mutation"),
    });
    own.subscriptionField("counts", {
      type: Counted,
      subscribe: async function* () {
        yield counted("event");
      },
    });

    const { data } = await run("{ users(limit: 1) { counted { a } } }", own);
    expect(data.users).toEqual([{ counted: { a: 1 } }]);
    expect((await run("mutation { count { b } }", own)).data.count.b).toBe(2);

    const response = await own.handle(
      new Request("http://localhost/graphql", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          accept: "text/event-stream",
        },
        body: JSON.stringify({ query: "subscription { counts { a } }" }),
      }),
    );
    expect(await response.text()).toContain('{"counts":{"a":1}}');
    expect(calls).toEqual(["user.a", "mutation.b", "event.a"]);
  });
});
