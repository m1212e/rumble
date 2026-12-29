// Writes of many rows: `returning: false`, which only counts them, and what the
// log says about updates that load too many or leave their rule.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { callers, outcomeOf } from "./guardedWrites";
import { until } from "./until";

const notes = pg.pgTable("notes", {
  id: pg.integer().primaryKey(),
  owner: pg.text().notNull(),
  state: pg.text().notNull(),
  text: pg.text(),
  parentId: pg.integer(),
});

const files = pg.pgTable("files", {
  id: pg.integer().primaryKey(),
  noteId: pg.integer().notNull(),
});

const relations = defineRelations({ notes, files }, (r) => ({
  notes: { parent: r.one.notes({ from: r.notes.parentId, to: r.notes.id }) },
}));

/** Notes 1 to 4 are ada's, 3 and 4 no drafts, 5 is bob's. */
async function setup(rules: (abilities: any) => void) {
  const db = await makeDBForTest(
    `create table notes (id int primary key, owner text not null, state text not null, text text, "parentId" int);
     create table files (id int primary key, "noteId" int not null references notes on delete cascade);
     insert into notes values (1, 'ada', 'draft', 'a', null), (2, 'ada', 'draft', 'a', 1),
       (3, 'ada', 'public', 'a', 3), (4, 'ada', 'public', 'a', 3), (5, 'bob', 'draft', 'a', null);
     insert into files values (1, 1), (2, 5);`,
    relations,
  );

  const warnings: string[] = [];
  const warn = (_: unknown, message: string) => warnings.push(message);
  const r: any = await rumble({
    db,
    missingIndexWarnings: false,
    logger: { logger: { ...console, info() {}, warn } as any },
  });

  r.abilities.notes.allow("read");
  r.abilities.files.allow("read");
  rules(r.abilities.notes);
  for (const table of ["notes", "files"]) {
    r.implementObject({ table });
    r.implementQuery({ table });
  }

  const as = callers<{ me: string }>(r);
  const guard = <T>(body: (guarded: any) => Promise<T>) =>
    outcomeOf(as({ me: "ada" }, ({ guarded }) => body(guarded)));

  const stored = async () =>
    (await db.$client.query("select * from notes order by id")).rows;

  await r.execute({ query: "{ notes { id } }" }, { me: "ada" });
  db.statements.length = 0;
  warnings.length = 0;
  return { db, r, guard, stored, warnings };
}

const own = ({ context }: any) => ({ where: { owner: context.me } });
const all = { where: { id: { gte: 1 } } };
const loads = (statements: string[]) =>
  statements.some((s) => s.includes("FOR NO KEY UPDATE"));

describe("`returning: false`", () => {
  test("changes the rows the caller may, in one statement, and counts them", async () => {
    const { db, guard, stored } = await setup((notes) =>
      notes.allow(["update", "delete"]).when(own),
    );

    const updated = await guard((guarded) =>
      guarded.notes.update({ ...all, set: { text: "b" }, returning: false }),
    );

    expect(updated).toEqual({ value: 4 });
    expect((await stored()).map((note: any) => note.text)).toEqual([
      ...["b", "b", "b", "b", "a"],
    ]);

    const deleted = await guard((guarded) =>
      guarded.notes.delete({
        where: { state: "public" },
        returning: false,
      }),
    );

    expect(deleted).toEqual({ value: 2 });
    expect((await stored()).map((note: any) => note.id)).toEqual([1, 2, 5]);
    expect(loads(db.statements)).toBe(false);

    const none = await guard(async (guarded) => [
      await guarded.notes.update({
        where: { id: 9 },
        set: { text: "c" },
        returning: false,
      }),
      await guarded.notes.delete({ where: { id: 9 }, returning: false }),
      await guarded.notes.update({ ...all, set: {}, returning: false }),
    ]);

    expect(none).toEqual({ value: [0, 0, 2] });
  });

  // also where the condition is null afterwards
  test.each([{ owner: "bob" }, { parentId: null }])(
    "changes nothing when a row leaves the rule: %p",
    async (set) => {
      const { guard, stored } = await setup((notes) =>
        notes.allow("update").when(({ context }: any) => ({
          where: { owner: context.me, parentId: { gte: 1 } },
        })),
      );

      const before = await stored();
      const refused = await guard((guarded) =>
        guarded.notes.update({ ...all, set, returning: false }),
      );

      expect(refused).toMatchObject({ code: "FORBIDDEN" });
      expect(await stored()).toEqual(before);
    },
  );

  test("refuses columns the caller may not set", async () => {
    const { guard } = await setup((notes) =>
      notes.allow("update").when({ columns: ["text"] }),
    );

    const refused = await guard((guarded) =>
      guarded.notes.update({
        ...all,
        set: { state: "public" },
        returning: false,
      }),
    );

    expect(refused).toMatchObject({ code: "FORBIDDEN" });
  });

  describe("loads the rows where Postgres can't check them:", () => {
    test("with an app level filter", async () => {
      const { db, guard } = await setup((notes) => {
        notes.allow(["update", "delete"]).when(own);
        notes
          .filter(["update", "delete"])
          .by(({ entities }: any) => entities.filter((n: any) => n.id !== 2));
      });

      const counts = await guard(async (guarded) => [
        await guarded.notes.update({
          ...all,
          set: { text: "b" },
          returning: false,
        }),
        await guarded.notes.delete({ ...all, returning: false }),
      ]);

      expect(counts).toEqual({ value: [3, 3] });
      expect(loads(db.statements)).toBe(true);
    });

    test("with a column granted on some of them", async () => {
      const { guard, stored } = await setup((notes) => {
        notes.allow("update").when({ columns: ["text"] });
        notes
          .allow("update")
          .when({ where: { state: "draft" }, columns: ["owner"] });
      });

      const change = (state: string) =>
        guard((guarded) =>
          guarded.notes.update({
            where: { state },
            set: { owner: "eve" },
            returning: false,
          }),
        );

      expect(await change("public")).toMatchObject({ code: "FORBIDDEN" });
      expect(await change("draft")).toEqual({ value: 3 });
      expect((await stored()).map((note: any) => note.owner)).toEqual([
        ...["eve", "eve", "ada", "ada", "eve"],
      ]);
    });

    test("with a rule that reads the table again", async () => {
      const { guard, stored } = await setup((notes) =>
        notes.allow("update").when({ where: { parent: { state: "public" } } }),
      );

      // 3 is its own parent
      const before = await stored();
      const refused = await guard((guarded) =>
        guarded.notes.update({
          ...all,
          set: { state: "draft" },
          returning: false,
        }),
      );

      expect(refused).toMatchObject({ code: "FORBIDDEN" });
      expect(await stored()).toEqual(before);
    });
  });

  test("subscriptions hear of it, also of rows deleted along", async () => {
    const { r, guard } = await setup((notes) =>
      notes.allow(["update", "delete"]).when(own),
    );

    const subscribe = async (query: string) => {
      const results: any[] = [];
      const running = r.subscribe({ query }, { me: "ada" });
      void (async () => {
        for await (const { data } of running) {
          results.push(data);
        }
      })();

      await until(() => results.length === 1);
      return { results, stop: () => running.return() };
    };

    const texts = await subscribe("subscription { notes { text } }");
    const attached = await subscribe("subscription { files { id } }");
    await guard((guarded) =>
      guarded.notes.update({ ...all, set: { text: "b" }, returning: false }),
    );

    await until(() => texts.results.length === 2);
    await guard((guarded) =>
      guarded.notes.delete({ where: { id: 1 }, returning: false }),
    );

    await until(() => attached.results.length === 2);
    expect(attached.results[1]).toEqual({ files: [{ id: "2" }] });
    await texts.stop();
    await attached.stop();
  });
});

describe("the log", () => {
  test("says once that a write loads many rows", async () => {
    const { db, guard, warnings } = await setup((notes) =>
      notes.allow("update"),
    );

    const update = (options = {}) =>
      guard(async (guarded) => {
        const set = { text: "b" };
        await guarded.notes.update({ ...all, set, ...options });
      });

    await update();
    expect(warnings).toEqual([]);

    await db.$client.query(
      "insert into notes select n, 'ada', 'draft' from generate_series(10, 10010) n",
    );
    await update({ returning: false });
    expect(warnings).toEqual([]);

    await update();
    await update();
    expect(warnings).toEqual([
      expect.stringContaining("`update` on `notes` loaded 10006 rows"),
    ]);
  }, 30_000);

  test.each([
    ["the rows", {}],
    ["the number of rows", { returning: false }],
  ])(
    "names the rule a row left, for an update that answers %s",
    async (_, options) => {
      const { guard, warnings } = await setup((notes) => {
        notes.allow("update").when(({ context }: any) => ({
          where: { owner: context.me, state: "draft" },
        }));
        notes.allow("update").when({ where: { owner: "eve" } });
      });

      const publish = () =>
        guard((guarded) =>
          guarded.notes.update({
            where: { id: 1 },
            set: { state: "public" },
            ...options,
          }),
        );

      expect(await publish()).toMatchObject({ code: "FORBIDDEN" });
      expect(await publish()).toMatchObject({ code: "FORBIDDEN" });
      expect(warnings).toEqual([
        expect.stringMatching(
          /^`update` on `notes` set `state` and was rolled back: a row no longer matched the ability at \S*massWrites\.test\.ts:\d+:\d+, because of its condition on `state`\. What allows/,
        ),
      ]);
    },
  );

  test("names the filter of the app that dropped a row", async () => {
    const { guard, warnings } = await setup((notes) => {
      notes.allow("update").when(own);
      notes
        .filter("update")
        .by(({ entities }: any) =>
          entities.filter((note: any) => note.state === "draft"),
        );
    });

    await guard((guarded) =>
      guarded.notes.update({ where: { id: 1 }, set: { state: "public" } }),
    );

    expect(warnings).toEqual([
      expect.stringContaining(
        'the `filter("update")` of the table dropped a row',
      ),
    ]);
  });
});
