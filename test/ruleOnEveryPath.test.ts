// One rule, many ways in: each way to read or write rows has to reach exactly
// the rows the rule for its action grants. Drizzle takes the same filter
// objects as rules do, so it says which rows those are.
import { describe, expect, test } from "bun:test";
import { defineRelations, eq } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { type Random, random, SEED } from "./random";

const person = pg.pgTable("person", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  vip: pg.boolean(),
});

const note = pg.pgTable("note", {
  id: pg.text().primaryKey(),
  title: pg.text().notNull(),
  rank: pg.integer(),
  tags: pg.text().array(),
  ownerId: pg.text(),
  mark: pg.integer(),
});

const comment = pg.pgTable("comment", {
  id: pg.text().primaryKey(),
  text: pg.text(),
  noteId: pg.text(),
});

const tables = { person, note, comment };
const relations = defineRelations(tables, (r) => ({
  person: { notes: r.many.note({ from: r.person.id, to: r.note.ownerId }) },
  note: {
    owner: r.one.person({ from: r.note.ownerId, to: r.person.id }),
    comments: r.many.comment({ from: r.note.id, to: r.comment.noteId }),
  },
  comment: { note: r.one.note({ from: r.comment.noteId, to: r.note.id }) },
}));

const ddl = `
  create table person (id text primary key, name text not null, vip boolean);
  create table note (id text primary key, title text not null, rank integer, tags text[], "ownerId" text, mark integer);
  create table comment (id text primary key, text text, "noteId" text);
  insert into person values ('p1', 'Ada', true), ('p2', 'Bob', false), ('p3', 'Ann', null);
  insert into note values
    ('n1', 'alpha', 1, '{x,y}', 'p1'), ('n2', 'beta', 2, '{x}', 'p2'),
    ('n3', 'gamma', null, null, null), ('n4', 'alpha beta', 4, '{}', 'p3'),
    ('n5', 'delta', 2, '{y}', 'p1'), ('n6', 'beta gamma', null, '{x,z}', 'p2'),
    ('n7', 'Alpha', 1, null, 'p3'), ('n8', 'eps', 3, '{z}', null);
  insert into comment values
    ('c1', 'good', 'n1'), ('c2', 'bad', 'n1'), ('c3', 'good', 'n2'),
    ('c4', null, 'n4'), ('c5', 'bad', 'n6'), ('c6', 'good', null);
  analyze person, note, comment;
`;

const actions = ["read", "create", "update", "delete", "inspect"] as const;
type Rules = Partial<Record<(typeof actions)[number], object>>;
type Tools = Record<"guarded" | "transaction", any>;

async function setup() {
  const db = await makeDBForTest(ddl, relations);
  const reported: string[] = [];
  const r = await rumble({
    db,
    actions: [...actions],
    context: (): any => ({}),
    onError: (message) => reported.push(message),
  });

  // the caller brings the rules for notes along, everything else is open
  for (const action of actions) {
    r.abilities.note
      .allow(action)
      .when(({ context }) => ({ where: context[action] }));
  }

  r.abilities.person.allow("read");
  r.abilities.comment.allow("read");
  for (const table of ["person", "note", "comment"] as const) {
    r.implementObject({ table });
    r.implementQuery({ table });
  }

  r.implementCount({ table: "note" });
  r.mutationField("run", {
    type: "Boolean",
    resolve: async (tools) => {
      await tools.context.run(tools);
      return true;
    },
  });

  const query = async (text: string, rules: Rules) => {
    const { data, errors } = await r.execute({ query: text }, rules);
    expect(errors).toBeUndefined();
    return data as any;
  };

  /**
   * Runs `fn` in a resolver and returns what it returned.
   */
  const inResolver = async <T>(
    rules: Rules,
    fn: (tools: Tools) => Promise<T>,
  ) => {
    let result: T | undefined;
    const run = async (tools: Tools) => {
      result = await fn(tools);
    };

    await r.execute({ query: "mutation { run }" }, { ...rules, run });
    const failures = reported.splice(0);
    if (failures.length > 0) {
      throw new Error(`${JSON.stringify(rules)}: ${failures.join()}`);
    }

    return result as T;
  };

  /**
   * Runs `fn` in a transaction and takes back what it wrote.
   */
  const undone = <T>(
    rules: Rules,
    fn: (tools: Tools & { tx: any }) => Promise<T>,
  ) =>
    inResolver(rules, async ({ transaction }) => {
      let result: T | undefined;
      const enough = new Error("enough");
      await transaction(async (tools: Tools & { tx: any }) => {
        result = await fn(tools);
        throw enough;
      }).catch((error: unknown) => {
        expect(error).toBe(enough);
      });

      return result as T;
    });

  return { r, db, query, inResolver, undone };
}

const idsOf = (rows: { id: string }[]) => rows.map((row) => row.id).toSorted();

const anyNote = { id: { isNotNull: true } };

/**
 * A random rule for notes. `comments` allows conditions on them.
 */
function rule(r: Random, depth: number, comments = true) {
  const titles = ["alpha", "beta", "gamma", "eps", "alpha beta"];
  const onTitle = [
    () => ({ title: r.pick(titles) }),
    () => ({ title: { like: r.pick(["alpha%", "%a", "%beta%", "_e%"]) } }),
    () => ({ title: { ilike: r.pick(["ALPHA%", "%GAMMA", "%l%"]) } }),
    () => ({ title: { notIn: r.some(titles, 0.4) } }),
    () => ({ title: { gt: r.pick(titles) } }),
  ];

  // What can be null comes up once in a rule. The engine sees that `rank <> 1
  // and rank = 1` is never true, but for no rank it is null to Postgres.
  const nullable: (() => object)[][] = [
    [
      () => ({ rank: r.int(1, 4) }),
      () => ({ rank: { ne: r.int(1, 4) } }),
      () => ({ rank: { gte: r.int(1, 4) } }),
      () => ({ rank: { in: r.some([1, 2, 3, 4], 0.4) } }),
      () => ({ rank: { isNull: true } }),
    ],
    [
      () => ({ tags: { eq: r.pick([["x"], ["x", "z"], []]) } }),
      () => ({ tags: { isNotNull: true } }),
    ],
    [
      () => ({ owner: { name: { like: r.pick(["A%", "%b", "Ann"]) } } }),
      () => ({ owner: { vip: r.chance(0.5) } }),
      () => ({ ownerId: { isNotNull: true } }),
    ],
    [
      () => ({ comments: { text: r.pick(["good", "bad"]) } }),
      () => ({ comments: { text: { isNull: true } } }),
    ],
  ].slice(0, comments ? 4 : 3);

  const column = () =>
    nullable.length > 0 && r.chance(0.7)
      ? r.pick(nullable.splice(r.int(0, nullable.length - 1), 1)[0]!)()
      : r.pick(onTitle)();

  const nested = (depth: number): object => {
    if (depth === 0 || r.chance(0.2)) {
      return column();
    }

    const inner = () => nested(depth - 1);
    return r.pick([
      () => ({ NOT: inner() }),
      () => ({ OR: [inner(), inner()] }),
      () => ({ AND: [inner(), inner()] }),
      () => ({ OR: [inner(), { NOT: inner() }], ...column() }),
    ])();
  };

  return nested(depth);
}

describe("a rule reaches the same rows on every path", async () => {
  const { r, db, query, inResolver, undone } = await setup();
  const everyId = idsOf(await db.query.note.findMany());

  type Action = (typeof actions)[number];
  const paths: [string, Action, (rules: Rules) => Promise<string[]>][] = [
    [
      "a list",
      "read",
      async (rules) => idsOf((await query("{ notes { id } }", rules)).notes),
    ],
    [
      "single rows",
      "read",
      async (rules) => {
        const found: string[] = [];
        for (const id of everyId) {
          const one = `{ note(id: "${id}") { id } }`;
          const { data, errors } = await r.execute({ query: one }, rules);
          if (errors) {
            expect(errors[0]!.message).toBe("note not found");
          } else {
            found.push((data as any).note.id);
          }
        }

        return found;
      },
    ],
    [
      "the notes of comments and people",
      "read",
      async (rules) => {
        const { people, comments, notes } = await query(
          "{ people { notes { id } } comments { note { id } } notes { id ownerId comments { id } } }",
          rules,
        );

        const behind = [
          ...people.flatMap((p: any) => p.notes),
          ...comments.flatMap((c: any) => c.note ?? []),
        ];

        // notes without an owner or a comment are behind nothing
        const loose = notes.filter(
          (n: any) => n.ownerId === null && n.comments.length === 0,
        );

        const ids = new Set(idsOf([...behind, ...loose]));
        return [...ids];
      },
    ],
    [
      "a subscription",
      "read",
      async (rules) => {
        const query = "subscription { notes { id } }";
        const results = r.subscribe({ query }, rules);
        const { value }: any = await results.next();
        await results.return?.();
        return idsOf(value.data.notes);
      },
    ],
    [
      "guarded.findMany",
      "read",
      (rules) =>
        inResolver(rules, async ({ guarded }) =>
          idsOf(await guarded.note.findMany()),
        ),
    ],
    [
      "guarded.findMany with an action",
      "inspect",
      (rules) =>
        inResolver(rules, async ({ guarded }) =>
          idsOf(await guarded.note.findMany({ action: "inspect" })),
        ),
    ],
    [
      "guarded.findFirst",
      "read",
      (rules) =>
        inResolver(rules, async ({ guarded }) => {
          const find = (id: string) =>
            guarded.note.findFirst({ where: { id } });

          const rows = await Promise.all(everyId.map(find));
          return idsOf(rows.filter((row) => row));
        }),
    ],
    [
      "guarded.sql",
      "inspect",
      (rules) =>
        inResolver(rules, async ({ guarded }) => {
          const canInspect = await guarded.note.sql("inspect");
          return idsOf(await db.select().from(note).where(canInspect()));
        }),
    ],
    [
      "guarded.update",
      "update",
      (rules) =>
        undone(rules, async ({ guarded, tx }) => {
          await guarded.note.update({ where: anyNote, set: { mark: 1 } });
          return idsOf(await tx.select().from(note).where(eq(note.mark, 1)));
        }),
    ],
    [
      // it answers the row, so this caller may read every one
      "guarded.updateOne",
      "update",
      ({ update }) =>
        undone({ update }, async ({ guarded, tx }) => {
          for (const id of everyId) {
            await guarded.note
              .updateOne({ where: { id }, set: { mark: 1 } })
              .catch((e: any) => expect(e.code).toBe("NOT_FOUND"));
          }

          return idsOf(await tx.select().from(note).where(eq(note.mark, 1)));
        }),
    ],
    [
      "guarded.delete",
      "delete",
      (rules) =>
        undone(rules, async ({ guarded, tx }) => {
          await guarded.note.delete({ where: anyNote });
          const left = new Set(idsOf(await tx.select().from(note)));
          return everyId.filter((id) => !left.has(id));
        }),
    ],
  ];

  const next = random();
  const cases = Array.from({ length: 25 }, (): Rules => {
    const read = rule(next, 2);
    const others = [rule(next, 2), rule(next, 2), rule(next, 2)] as const;
    const [update, inspect, remove] = others;
    return { read, update, inspect, delete: remove };
  });

  const granted = async (where: any) =>
    idsOf(await db.query.note.findMany({ where }));

  test("the rules of this test grant some rows, but not all", async () => {
    const sizes = await Promise.all(
      cases.map(async ({ read }) => (await granted(read)).length),
    );

    const some = sizes.filter((n) => n > 0 && n < everyId.length);
    expect(some.length).toBeGreaterThan(cases.length / 2);
  });

  for (const [name, action, reach] of paths) {
    test(name, async () => {
      for (const rules of cases) {
        const expected = await granted(rules[action]);
        const found = await reach(rules);
        if (!Bun.deepEquals(found, expected)) {
          throw new Error(
            `seed ${SEED}: ${JSON.stringify(rules[action])} grants ${expected}, reached ${found}`,
          );
        }
      }
    });
  }

  test("counts", async () => {
    for (const rules of cases) {
      const expected = (await granted(rules.read)).length;
      const { notesCount } = await query("{ notesCount }", rules);
      const count = await inResolver(rules, ({ guarded }) =>
        guarded.note.count(),
      );

      expect({ seed: SEED, rules, notesCount, count }).toEqual({
        seed: SEED,
        rules,
        notesCount: expected,
        count: expected,
      });
    }
  });

  test("new rows, which the rule has to grant once they are written", async () => {
    const rows = await db.query.note.findMany();
    for (let i = 0; i < 15; i++) {
      const create = rule(next, 2, false);
      const added = await undone({ create }, async ({ guarded }) => {
        const ids: string[] = [];
        for (const row of rows) {
          await guarded.note.insert({ ...row, id: `new ${row.id}` }).then(
            () => ids.push(row.id),
            (e: any) =>
              expect(e.message).toBe("Not allowed to create this `note`"),
          );
        }

        return ids.toSorted();
      });

      expect({ seed: SEED, create, added }).toEqual({
        seed: SEED,
        create,
        added: await granted(create),
      });
    }
  });

  // Two values of an array column in one OR become an `in` that Postgres
  // refuses. Lists work, everything else fails with "Unexpected error.".
  test.failing("a rule that grants two values of an array column", async () => {
    const read = { OR: [{ tags: { eq: ["x"] } }, { tags: { eq: ["y"] } }] };
    expect(await query("{ notes { id } }", { read })).toEqual({
      notes: [{ id: "n2" }, { id: "n5" }],
    });

    expect(await query("{ notesCount }", { read })).toEqual({ notesCount: 2 });
  });
});

describe("a rule on a column of a related row", async () => {
  const { query, undone } = await setup();

  // `owner.name` is null for the notes without an owner
  const onOwner = {
    read: (n: any) => n.owner.name.like("A%"),
    update: (n: any) => n.owner.name.like("A%"),
  };

  const notOnOwner = {
    read: (n: any) => n.owner.name.like("A%").not(),
    update: (n: any) => n.owner.name.like("A%").not(),
  };

  const reached = async (rules: Rules) => ({
    list: idsOf((await query("{ notes { id } }", rules)).notes),
    update: await undone(rules, async ({ guarded, tx }) => {
      await guarded.note.update({ where: anyNote, set: { mark: 1 } });
      return idsOf(await tx.select().from(note).where(eq(note.mark, 1)));
    }),
  });

  test("lists and updates reach the same rows", async () => {
    const ids = ["n1", "n4", "n5", "n7"];
    expect(await reached(onOwner)).toEqual({ list: ids, update: ids });
  });

  // The list leaves out the notes without an owner, the update changes them.
  test.failing("lists and updates reach the same rows with `not`", async () => {
    const { list, update } = await reached(notOnOwner);
    expect(update).toEqual(list);
  });
});
