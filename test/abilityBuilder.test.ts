import { describe, expect, test } from "bun:test";
import { RumbleError, rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

// Ported from abilityBuilder.test.ts: the registration and resolution rules,
// checked through what callers get to see. The old file also checked the
// shape of drizzle `where` objects and column flags, which the engine has no
// more (see perRowColumns.test.ts for masks).

async function setup(defaultLimit?: number) {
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

  /** How many users the caller may `action`, through the request tools. */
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

describe("ability builder", () => {
  test("allow() after the first request throws", async () => {
    const { r, finish, ids } = await setup();
    r.abilityBuilder.users.allow("read");
    finish();
    await ids();
    expect(() => r.abilityBuilder.users.allow("read")).toThrow(RumbleError);
  });

  test("configuring after the first request names the call and its table or type", async () => {
    const { r, finish, ids } = await setup();
    finish();
    await ids();

    const late: any = r;
    const users = late.abilityBuilder.users;
    const table = { table: "users" };
    const calls: [call: string, run: () => unknown][] = [
      ["abilityBuilder.users.allow()", () => users.allow("read")],
      ["abilityBuilder.users.filter()", () => users.filter("read")],
      ["abilityBuilder.users.hideFromAI()", () => users.hideFromAI()],
      [
        `implementObject({ table: "users" })`,
        () => late.implementObject(table),
      ],
      [`implementQuery({ table: "users" })`, () => late.implementQuery(table)],
      [`implementCount({ table: "users" })`, () => late.implementCount(table)],
      [`queryField("late")`, () => late.queryField("late", {})],
      [`mutationField("late")`, () => late.mutationField("late", {})],
      [`subscriptionField("late")`, () => late.subscriptionField("late", {})],
      [`scalar("Late")`, () => late.scalar("Late", {})],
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
    r.abilityBuilder.users.allow(["read", "update"]);
    finish();
    expect(await count("update")).toBe(data.users.length);
    expect(await count("delete")).toBe(0);
  });

  test("when() chained on allow() replaces the unrestricted default", async () => {
    const { r, finish, ids, me } = await setup();
    r.abilityBuilder.users
      .allow("read")
      .when(({ userId }) => ({ where: (u) => u.id.eq(userId) }));

    finish();
    expect(await ids()).toEqual([me]);
  });

  test("when() on a separate allow() after a bare allow() is ignored", async () => {
    const { r, finish, ids, data } = await setup(1000);
    r.abilityBuilder.users.allow("read");

    r.abilityBuilder.users
      .allow("read")
      .when(({ userId }) => ({ where: (u) => u.id.eq(userId) }));

    finish();
    expect((await ids()).length).toBe(data.users.length);
  });

  test("a bare allow() after when() keeps the restricted filters", async () => {
    const { r, finish, ids, me } = await setup(1000);
    r.abilityBuilder.users
      .allow("read")
      .when(({ userId }) => ({ where: (u) => u.id.eq(userId) }));

    r.abilityBuilder.users.allow("read");
    finish();
    expect(await ids()).toEqual([me]);
  });

  test("nothing registered blocks everything", async () => {
    const { finish, ids } = await setup();
    finish();
    expect(await ids()).toEqual([]);
  });

  test("a dynamic condition returning nothing grants nothing", async () => {
    const { r, finish, ids } = await setup();
    r.abilityBuilder.users.allow("read").when(() => undefined);
    finish();
    expect(await ids()).toEqual([]);
  });

  test('a dynamic condition returning "allow" overrides every other', async () => {
    const { r, finish, ids, data, me } = await setup(1000);
    r.abilityBuilder.users.allow("read").when({ where: (u) => u.id.eq(me) });
    r.abilityBuilder.users.allow("read").when(() => "allow");
    finish();
    expect((await ids()).length).toBe(data.users.length);
  });

  test("several conditions combine with OR", async () => {
    const { r, finish, ids, data } = await setup();
    const [a, b] = data.users;
    r.abilityBuilder.users.allow("read").when({ where: (u) => u.id.eq(a!.id) });

    r.abilityBuilder.users
      .allow("read")
      .when(async () => ({ where: (u) => u.id.eq(b!.id) }));

    finish();
    expect(await ids()).toEqual([a!.id, b!.id].sort());
  });

  test("a grant without where, ORed with one, grants every row without its limit", async () => {
    const { r, finish, ids, data, me } = await setup(1000);
    r.abilityBuilder.users.allow("read").when({ where: (u) => u.id.eq(me) });
    r.abilityBuilder.users.allow("read").when({ limit: 3 });
    finish();
    expect((await ids()).length).toBe(data.users.length);
  });

  test("a throwing condition fails the request", async () => {
    const { r, finish } = await setup();
    r.abilityBuilder.users.allow("read").when(() => {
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
    r.abilityBuilder.users.allow("read").when(({ userId }) => {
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

  test("the ability limit applies, capped by the default limit", async () => {
    const limited = await setup();
    limited.r.abilityBuilder.users.allow("read").when({ limit: 3 });
    limited.finish();
    expect((await limited.ids()).length).toBe(3);

    const capped = await setup(2);
    capped.r.abilityBuilder.users.allow("read").when({ limit: 3 });
    capped.finish();
    expect((await capped.ids()).length).toBe(2);
  });
});
