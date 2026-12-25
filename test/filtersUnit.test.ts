// The typed filter surface: and/or/not, relation paths (belongs-to, has-one,
// has-many), and the errors for names that do not exist; plus the ability
// builder's static filter rules.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { and, Filter, not, or, RumbleError, rumble } from "../lib/ts";
import { makeDBForTest, makeSeededDBInstanceForTest } from "./db/db";

async function setup() {
  const seeded = await makeSeededDBInstanceForTest();
  const r = await rumble({ db: seeded.db });
  r.abilities.users.allow("read");
  r.abilities.posts.allow("read");
  r.abilities.comments.allow("read");
  r.implementObject({ table: "users" });
  r.implementObject({ table: "posts" });
  r.implementObject({ table: "comments" });
  r.implementQuery({ table: "users" });

  let where: () => Filter = () => Filter.always();
  let table = "posts";
  r.queryField("ids", {
    type: ["String"],
    resolve: async ({ guarded }) =>
      ((await (guarded as any)[table].findMany({ where: where() })) as any[])
        .map((row) => row.id)
        .sort(),
  });

  /**
   * The ids of `t`'s rows matching the filter `make` builds.
   */
  const ids = async (t: string, make: () => Filter) => {
    table = t;
    where = make;

    const res: any = await r.execute({ query: "{ ids }" }, {});
    if (res.errors) {
      throw new Error(res.errors[0].message);
    }

    return res.data.ids as string[];
  };

  return { r, ids, ...seeded.data };
}

const sorted = (rows: { id: string }[]) => rows.map((r) => r.id).sort();

describe("combinators", async () => {
  const { r, ids, posts, users } = await setup();
  const [a, b] = posts;
  const p = r.fields.posts;

  test("or matches rows matching any filter, skipping undefined ones", async () => {
    expect(
      await ids("posts", () => or(p.id.eq(a!.id), undefined, p.id.eq(b!.id))),
    ).toEqual([a!.id, b!.id].sort());
  });

  test("an empty or matches nothing, an empty and everything", async () => {
    expect(await ids("posts", () => or())).toEqual([]);
    expect(await ids("posts", () => and(undefined))).toEqual(sorted(posts));
  });

  test("and needs every filter", async () => {
    expect(
      await ids("posts", () => and(p.id.eq(a!.id), p.ownerId.eq(a!.ownerId!))),
    ).toEqual([a!.id]);

    expect(
      await ids("posts", () => and(p.id.eq(a!.id), p.id.eq(b!.id))),
    ).toEqual([]);
  });

  test("not inverts a filter", async () => {
    expect(await ids("posts", () => not(p.id.eq(a!.id)))).toEqual(
      sorted(posts.filter((x) => x.id !== a!.id)),
    );
  });

  test("a filter used in or stays usable on its own", async () => {
    const one = p.id.eq(a!.id);
    expect(await ids("posts", () => or(one, p.id.eq(b!.id)))).toHaveLength(2);
    expect(await ids("posts", () => one)).toEqual([a!.id]);
  });

  test("relation paths: through a belongs-to, and some/none/every of a has-many", async () => {
    const owner = users.find((u) => posts.some((x) => x.ownerId === u.id))!;
    expect(await ids("posts", () => p.author.email.eq(owner.email))).toEqual(
      sorted(posts.filter((x) => x.ownerId === owner.id)),
    );

    const u = r.fields.users;
    const withPosts = sorted(
      users.filter((x) => posts.some((y) => y.ownerId === x.id)),
    );

    expect(await ids("users", () => u.posts.some())).toEqual(withPosts);

    expect(
      await ids("users", () => u.posts.none((x: any) => x.id.isNotNull())),
    ).toEqual(sorted(users.filter((x) => !withPosts.includes(x.id))));

    // every post of theirs is the one post: owners of exactly `a`
    const onlyA = users.filter((x) => {
      const own = posts.filter((y) => y.ownerId === x.id);
      return own.length === 0 || own.every((y) => y.id === a!.id);
    });

    expect(
      await ids("users", () => u.posts.every((x: any) => x.id.eq(a!.id))),
    ).toEqual(sorted(onlyA));
  });

  test("fields are looked up once and stay usable", async () => {
    expect(p.author.email).toBe(p.author.email);
    expect(r.fields.posts.id).toBe(p.id);

    // the same field with different values
    const both = [p.id.eq(a!.id), p.id.eq(b!.id)];
    expect(await ids("posts", () => both[0]!)).toEqual([a!.id]);
    expect(await ids("posts", () => both[1]!)).toEqual([b!.id]);
  });

  test("and and or refuse what is no filter", () => {
    expect(() => and({ id: "1" } as any)).toThrow(
      new RumbleError('rumble: `and` and `or` take filters, got {"id":"1"}'),
    );
  });

  test("a callback of some, none or every has to return a filter", () => {
    const u = r.fields.users as any;
    expect(() => u.posts.some(() => undefined)).toThrow(
      new RumbleError(
        'rumble: `some` on "posts" needs a function that returns a filter, got undefined',
      ),
    );

    expect(() => u.posts.every({ id: "1" })).toThrow(
      new RumbleError(
        'rumble: `every` on "posts" needs a function of the fields, got {"id":"1"}',
      ),
    );

    // what it throws comes out as it is
    const mine = new Error("mine");
    expect(() =>
      u.posts.none(() => {
        throw mine;
      }),
    ).toThrow(mine);
  });

  test("names that do not exist are refused", () => {
    expect(() => (p as any).nope).toThrow(
      'rumble: "posts" has no field "nope"',
    );

    expect(() => (p as any).author.nope).toThrow(
      'rumble: "users" has no field "nope"',
    );

    expect(() => (r.fields as any).nothing.id).toThrow(
      'rumble: unknown table "nothing"',
    );

    // symbols are no field names
    expect((p as any)[Symbol.iterator]).toBeUndefined();
  });
});

test("columns may be named like the methods of every object", async () => {
  const odd = pg.pgTable("odd", {
    id: pg.text().primaryKey(),
    constructor: pg.text("kind"),
    toString: pg.text("label"),
  } as any);

  const db = await makeDBForTest(
    `create table odd (id text primary key, kind text, label text);
     insert into odd values ('1', 'a', 'x'), ('2', 'b', 'y');`,
    defineRelations({ odd }, () => ({})),
  );

  const r: any = await rumble({ db });
  r.abilities.odd.allow("read").when({
    where: (o: any) => or(o.constructor.eq("a"), o.toString.eq("nothing")),
  });
  r.queryField("ids", {
    type: ["String"],
    resolve: async ({ guarded }: any) =>
      (await guarded.odd.findMany()).map((row: any) => row.id),
  });

  expect(await r.execute({ query: "{ ids }" }, {})).toEqual({
    data: { ids: ["1"] },
  });
});

test("abilities and fields list the tables and can be returned from async functions", async () => {
  const { r } = await setup();
  for (const byTable of [r.abilities, r.fields]) {
    expect(Object.keys(byTable)).toContain("posts");
    expect(await (async () => byTable)()).toBe(byTable);
  }
});

describe("has-one paths", () => {
  test("a filter goes through a has-one relation", async () => {
    const people = pg.pgTable("people", { id: pg.text().primaryKey() });
    const profiles = pg.pgTable("profiles", {
      id: pg.text().primaryKey(),
      personId: pg.text("person_id").notNull(),
      bio: pg.text(),
    });

    const db = await makeDBForTest(
      `create table people (id text primary key);
       create table profiles (id text primary key, person_id text not null, bio text);
       insert into people values ('ada'), ('bob'), ('cy');
       insert into profiles values ('p1', 'ada', 'math'), ('p2', 'bob', 'art');`,
      defineRelations({ people, profiles }, (r) => ({
        people: {
          profile: r.one.profiles({
            from: r.people.id,
            to: r.profiles.personId,
          }),
        },
      })),
    );

    const r = await rumble({ db });
    r.abilities.people.allow("read");
    r.abilities.profiles.allow("read");
    r.implementObject({ table: "people", refName: "Person" });

    r.queryField("byBio", {
      type: ["String"],
      args: { bio: "String" },
      resolve: async ({ args, guarded: tools }) =>
        (
          await tools.people.findMany({
            where: (x) => (x as any).profile.bio.eq(args.bio),
          })
        ).map((row: any) => row.id),
    });

    const res: any = await r.execute({ query: `{ byBio(bio: "math") }` }, {});
    expect(res).toEqual({ data: { byBio: ["ada"] } });

    // the other side, which the engine adds, is no field
    const pair = "__people_profile";
    expect(() => (r.fields.profiles as any)[pair]).toThrow("has no field");
  });
});

describe("abilities", () => {
  test("a filter given to when is the rule's condition", async () => {
    const { r, posts } = await setup();
    const a = posts[0]!;
    r.abilities.posts.allow("update").when(r.fields.posts.id.eq(a.id));
    r.implementObject({ table: "posts" });

    r.queryField("updatable", {
      type: ["String"],
      resolve: async ({ guarded }) =>
        (await guarded.posts.findMany({ action: "update" })).map((x) => x.id),
    });

    const res: any = await r.execute({ query: "{ updatable }" }, {});
    expect(res).toEqual({ data: { updatable: [a.id] } });
  });

  test("column maps: only `false` entries leave out those columns, an empty map grants none", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const user = [...data.users].sort((a, b) => a.id.localeCompare(b.id))[0]!;
    const read = async (columns: Record<string, boolean>) => {
      const r = await rumble({ db });
      r.abilities.users.allow("read").when({ columns } as any);
      r.implementObject({ table: "users" });
      r.implementQuery({ table: "users" });

      return r.execute(
        {
          query: `{ users(limit: 1, orderBy: { id: asc }) { firstName lastName } }`,
        },
        {},
      );
    };

    // `lastName: false` alone: every other column stays granted
    expect(await read({ lastName: false })).toEqual({
      data: { users: [{ firstName: user.firstName, lastName: null }] },
    });

    expect(await read({})).toEqual({
      data: { users: [{ firstName: null, lastName: null }] },
    });
  });

  test("an unknown table is refused", async () => {
    const { r } = await setup();
    expect(() => (r.fields as any).nothing).toThrow(
      new RumbleError('rumble: unknown table "nothing"'),
    );

    expect(() => (r.abilities as any).nothing).toThrow(
      new RumbleError('rumble: unknown table "nothing"'),
    );
  });
});
