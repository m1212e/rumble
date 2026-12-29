import { describe, expect, test } from "bun:test";
import { Filter, RumbleError, rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

// Ported from abilities.test.ts: the registration and resolution rules,
// checked through what callers get to see. The old file also checked the
// shape of drizzle `where` objects and column flags, which the engine has no
// more (see perRowColumns.test.ts for masks).

async function setup(defaultLimit?: number | null) {
  const { db, data } = await makeSeededDBInstanceForTest();
  const r = await rumble({
    db,
    defaultLimit,
    context: (_req, { event }: { event?: { userId: string } }) => ({
      userId: event?.userId ?? data.users[0]!.id,
    }),
  });

  const ids = async (query = "{ users { id } }") => {
    const res: any = await r.execute({ query }, { userId: data.users[0]!.id });
    if (res.errors) {
      throw new Error(res.errors[0].message);
    }

    return (res.data.users as { id: string }[]).map((u) => u.id).sort();
  };

  /**
   * How many users the caller may `action`, through the request tools.
   */
  const count = async (action: string) => {
    const res: any = await r.execute(
      { query: `{ check(action: "${action}") }` },
      { userId: data.users[0]!.id },
    );

    return res.data.check as number;
  };

  const finish = () => {
    r.implementObject({ table: "users" });
    r.implementQuery({ table: "users" });

    r.queryField("check", {
      type: "Int",
      args: { action: "String" },
      resolve: async ({ args, guarded: tools }) =>
        (await tools.users.findMany({ action: args.action as any })).length,
    });
  };

  return { r, data, ids, count, finish, me: data.users[0]!.id };
}

describe("abilities", () => {
  test("allow() after the first request throws", async () => {
    const { r, finish, ids } = await setup();
    r.abilities.users.allow("read");
    finish();
    await ids();
    expect(() => r.abilities.users.allow("read")).toThrow(RumbleError);
  });

  test("configuring after the first request names the call and its table or type", async () => {
    const { r, finish, ids } = await setup();
    finish();
    await ids();

    const late: any = r;
    const users = late.abilities.users;
    const table = { table: "users" };
    const calls: [call: string, run: () => unknown][] = [
      ["abilities.users.allow()", () => users.allow("read")],
      ["abilities.users.filter()", () => users.filter("read")],
      ["abilities.users.hideFromAI()", () => users.hideFromAI()],
      [
        `implementObject({ table: "users" })`,
        () => late.implementObject(table),
      ],
      [`implementQuery({ table: "users" })`, () => late.implementQuery(table)],
      [`implementCount({ table: "users" })`, () => late.implementCount(table)],
      [`queryField("late")`, () => late.queryField("late", {})],
      [`mutationField("late")`, () => late.mutationField("late", {})],
      [`subscriptionField("late")`, () => late.subscriptionField("late", {})],
      [`enumType("Late")`, () => late.enumType("Late", {})],
      [`inputType("Late")`, () => late.inputType("Late", {})],
      [`objectType("Late")`, () => late.objectType("Late", {})],
    ];

    for (const [call, run] of calls) {
      expect(run).toThrow(`rumble: ${call} must be called before`);
    }
  });

  test("allow() with an array registers every action", async () => {
    const { r, finish, count, data } = await setup(1000);
    r.abilities.users.allow(["read", "update"]);
    finish();
    expect(await count("update")).toBe(data.users.length);
    expect(await count("delete")).toBe(0);
  });

  test("when() chained on allow() replaces the unrestricted default", async () => {
    const { r, finish, ids, me } = await setup();
    r.abilities.users
      .allow("read")
      .when(({ context: { userId } }) => ({ where: (u) => u.id.eq(userId) }));

    finish();
    expect(await ids()).toEqual([me]);
  });

  test("a rule answers with a filter, a drizzle object, a function or nothing", async () => {
    const answers: [answer: (me: string) => unknown, all: boolean][] = [
      [(me) => ({ where: { id: me } }), false],
      [(me) => ({ where: (u: any) => u.id.eq(me) }), false],
      [() => Filter.always(), true],
      [() => ({ where: Filter.always() }), true],
      [() => ({}), true],
      [() => "allow", true],
    ];

    for (const [answer, all] of answers) {
      const { r, finish, ids, data, me } = await setup(1000);
      r.abilities.users.allow("read").when((() => answer(me)) as any);
      finish();
      expect(await ids()).toHaveLength(all ? data.users.length : 1);
    }

    for (const nothing of [null, undefined]) {
      const { r, finish, ids } = await setup();
      r.abilities.users.allow("read").when(() => nothing);
      finish();
      expect(await ids()).toEqual([]);
    }
  });

  test("a filter stays usable after a rule was built from it", async () => {
    const { r, finish, ids, data } = await setup(1000);
    const filter = Filter.always();
    r.abilities.users.allow("read").when(filter);
    r.abilities.users.allow("read").when({ where: filter });
    r.abilities.users.allow("read").when(() => filter);
    finish();
    await ids();
    expect(await ids()).toHaveLength(data.users.length);
  });

  test("an answer that is no grant is refused instead of granting every row", async () => {
    for (const answer of [false, "", "deny", 1, [], { limit: "5" }]) {
      const { r, finish, ids } = await setup();
      r.abilities.users.allow("read").when((() => answer) as any);
      finish();
      await expect(ids()).rejects.toThrow();
    }
  });

  test("a condition that is no grant throws right away", async () => {
    const { r } = await setup();
    const when = (condition: unknown) => () =>
      r.abilities.users.allow("read").when(condition as any);

    expect(when("allow")).toThrow('an ability of "users" needs a filter');
    expect(when({ where: 42 })).toThrow('expected a filter for "users"');
    expect(when({ limit: "5" })).toThrow("needs a whole number");
    expect(when({ columns: "id" })).toThrow("needs a list of names");
    expect(when({ columns: { id: 1 } })).toThrow("a map of booleans");
  });

  test("columns are a list, a map of shown or a map of hidden columns", async () => {
    const cases: [columns: any, id: boolean, email: boolean][] = [
      [["id"], true, false],
      [{ id: true }, true, false],
      [{ id: true, email: undefined }, true, false],
      [{ email: false }, true, false],
      [{ id: false }, false, true],
      [{}, false, false],
    ];

    for (const [columns, id, email] of cases) {
      const { r, finish, ids } = await setup();
      r.abilities.users.allow("read").when({ columns });
      finish();

      const readable = (query: string) =>
        ids(query).then(
          () => true,
          () => false,
        );

      expect(await readable("{ users { id } }")).toBe(id);
      expect(await readable("{ users { email } }")).toBe(email);
    }
  });

  test("an unrestricted allow() next to one with when() is refused", async () => {
    const unrestricted = (r: any) => r.abilities.users.allow("read");
    const restricted = (r: any) =>
      r.abilities.users
        .allow(["read", "update"])
        .when({ where: (u: any) => u.firstName.eq("Ada") });

    for (const rules of [
      [unrestricted, restricted],
      [restricted, unrestricted],
    ]) {
      const { r, finish, ids } = await setup();
      for (const rule of rules) {
        rule(r);
      }

      finish();
      await expect(ids()).rejects.toThrow(
        "`users` allows `read` both without and with conditions",
      );
    }
  });

  test("the same unrestricted allow() twice is fine", async () => {
    const { r, finish, ids, data } = await setup(1000);
    r.abilities.users.allow("read");
    r.abilities.users.allow(["read", "update"]);
    finish();
    expect((await ids()).length).toBe(data.users.length);
  });

  test("nothing registered blocks everything", async () => {
    const { finish, ids } = await setup();
    finish();
    expect(await ids()).toEqual([]);
  });

  test("a dynamic condition returning nothing grants nothing", async () => {
    const { r, finish, ids } = await setup();
    r.abilities.users.allow("read").when(() => undefined);
    finish();
    expect(await ids()).toEqual([]);
  });

  test('a dynamic condition returning "allow" overrides every other', async () => {
    const { r, finish, ids, data, me } = await setup(1000);
    r.abilities.users.allow("read").when({ where: (u) => u.id.eq(me) });
    r.abilities.users.allow("read").when(() => "allow");
    finish();
    expect((await ids()).length).toBe(data.users.length);
  });

  test("several conditions combine with OR", async () => {
    const { r, finish, ids, data } = await setup();
    const [a, b] = data.users;
    r.abilities.users.allow("read").when({ where: (u) => u.id.eq(a!.id) });

    r.abilities.users
      .allow("read")
      .when(async () => ({ where: (u) => u.id.eq(b!.id) }));

    finish();
    expect(await ids()).toEqual([a!.id, b!.id].sort());
  });

  test("a grant without where, ORed with one, grants every row without its limit", async () => {
    const { r, finish, ids, data, me } = await setup(1000);
    r.abilities.users.allow("read").when({ where: (u) => u.id.eq(me) });
    r.abilities.users.allow("read").when({ limit: 3 });
    finish();
    expect((await ids()).length).toBe(data.users.length);
  });

  test("a throwing condition fails the request", async () => {
    const { r, finish } = await setup();
    r.abilities.users.allow("read").when(() => {
      throw new Error("boom");
    });

    finish();

    const res: any = await r.execute(
      { query: "{ users { id } }" },
      { userId: "x" },
    );

    expect(res.errors?.length).toBe(1);
    expect(res.data?.users ?? null).toBeNull();
  });

  test("conditions run once per request and action", async () => {
    const { r, finish, me } = await setup();
    let calls = 0;
    r.abilities.users.allow("read").when(({ context: { userId } }) => {
      calls++;
      return { where: (u) => u.id.eq(userId) };
    });

    finish();

    await r.execute(
      { query: '{ a: users { id } b: users { id } c: user(id: "x") { id } }' },
      { userId: me },
    );

    expect(calls).toBe(1);
  });

  test("the ability limit does not hold back an update", async () => {
    const { r, finish, data, me } = await setup();
    r.abilities.users.allow(["read", "update"]).when({ limit: 3 });
    finish();
    r.mutationField("rename", {
      type: "Int",
      resolve: async ({ guarded }) =>
        (
          await guarded.users.update({
            where: Filter.always(),
            set: { firstName: "Ada" },
          })
        ).length,
    });

    const answer = await r.execute(
      { query: "mutation { rename }" },
      { userId: me },
    );

    expect(answer).toEqual({ data: { rename: data.users.length } });
  });

  describe("the default limit", () => {
    // more than the client may have
    const asked = "{ users(limit: 100000) { id } }";
    const counts = async (
      defaultLimit: number | null | undefined,
      ...rules: { limit?: number | null }[]
    ) => {
      const { r, finish, ids, data } = await setup(defaultLimit);
      for (const rule of rules) {
        r.abilities.users.allow("read").when(rule);
      }
      finish();
      const got = [(await ids()).length, (await ids(asked)).length];
      return got.map((n) => (n === data.users.length ? "all" : n));
    };

    test("is 100, whatever a client asks for", async () => {
      expect(await counts(undefined, {})).toEqual([100, 100]);
    });

    test("is off with null", async () => {
      expect(await counts(null, {})).toEqual(["all", "all"]);
    });

    test("gives way to the limit of a rule, larger or smaller", async () => {
      expect(await counts(5, { limit: 7 })).toEqual([7, 7]);
      expect(await counts(5, { limit: 3 })).toEqual([3, 3]);
      expect(await counts(5, { limit: null })).toEqual(["all", "all"]);
    });

    test("counts for the rules that name none", async () => {
      expect(await counts(5, { limit: 3 }, {})).toEqual([5, 5]);
      expect(await counts(5, { limit: 7 }, {})).toEqual([7, 7]);
      expect(await counts(5, { limit: undefined })).toEqual([5, 5]);
    });

    test("holds for the host's own reads that name no number", async () => {
      const { r, finish } = await setup(5);
      r.abilities.users.allow("read");
      finish();
      r.queryField("counts", {
        type: ["Int"],
        resolve: async ({ guarded }) => [
          (await guarded.users.findMany()).length,
          (await guarded.users.findMany({ limit: 8 })).length,
        ],
      });

      const answer = await r.execute({ query: "{ counts }" }, { userId: "" });
      expect(answer).toEqual({ data: { counts: [5, 8] } });
    });
  });
});
