// What guarded writes answer with, and what a mutation sees of the writes
// before it.
import { expect, test } from "bun:test";
import { defineRelations, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { callers, listener, outcomeOf } from "./guardedWrites";

const teams = pg.pgTable("teams", {
  id: pg.integer().primaryKey(),
  name: pg.text().notNull(),
});

const members = pg.pgTable(
  "members",
  {
    teamId: pg.integer("team_id").notNull(),
    person: pg.integer().notNull(),
    note: pg.text(),
  },
  (t) => [pg.primaryKey({ columns: [t.teamId, t.person] })],
);

const DDL = `
  create table teams (id int primary key, name text not null);
  create table members (team_id int not null, person int not null, note text,
    primary key (team_id, person));
  insert into teams values (1, 'red'), (2, 'blue');
  insert into members values (1, 7, 'captain');
`;

async function setup() {
  const relations = defineRelations({ teams, members }, (r) => ({
    teams: { members: r.many.members() },
    members: {
      team: r.one.teams({
        from: r.members.teamId,
        to: r.teams.id,
        optional: false,
      }),
    },
  }));

  const db = await makeDBForTest(DDL, relations);
  const { pubsub, announced } = listener();
  const r: any = await rumble({ db, pubsub });
  r.abilities.members.allow(["read", "create", "update", "delete"]);

  const refs = {
    team: r.implementObject({ table: "teams" }),
    member: r.implementObject({ table: "members" }),
  };

  r.implementQuery({ table: "teams" });
  const as = callers(r);
  return {
    r,
    db,
    refs,
    announced,
    run: <T>(body: (tools: any) => Promise<T>) => as({}, body),
  };
}

test("a mutation answers with the row it deleted", async () => {
  const { r, refs } = await setup();
  r.abilities.teams.allow("read");
  r.mutationField("leave", {
    type: refs.member,
    resolve: ({ guarded }: any) =>
      guarded.members.deleteOne({ where: { teamId: 1, person: 7 } }),
  });

  const leave = "mutation { leave { note team { name members { note } } } }";
  expect(await r.execute({ query: leave }, {})).toEqual({
    data: { leave: { note: "captain", team: { name: "red", members: [] } } },
  });
});

test("the fields of a mutation see what the ones before it changed", async () => {
  const { r, db, refs } = await setup();
  r.abilities.teams.allow("read").when(async () => {
    const mine = await db.select().from(members);
    return { where: { id: { in: mine.map(({ teamId }) => teamId) } } };
  });

  r.mutationField("join", {
    type: "Int",
    args: { team: "Int" },
    resolve: async ({ args, guarded }: any) => {
      await guarded.members.insert({ teamId: args.team, person: 7 });
      return args.team;
    },
  });

  r.mutationField("readable", {
    type: [refs.team],
    resolve: ({ guarded }: any) => guarded.teams.findMany(),
  });

  const query =
    "mutation { before: readable { id } join(team: 2) after: readable { id } }";

  expect(await r.execute({ query }, {})).toEqual({
    data: {
      before: [{ id: "1" }],
      join: 2,
      after: [{ id: "1" }, { id: "2" }],
    },
  });
});

test("many rows with a composite key are written in the order they came", async () => {
  const { run } = await setup();
  const rows = Array.from({ length: 35_000 }, (_, i) => ({
    teamId: 3 + (i % 7),
    person: 100_000 - i,
  }));

  const some = { teamId: { gt: 2 } };
  const lengths = await run(async ({ guarded }) => {
    const added = await guarded.members.insert(rows);
    expect(added.map(({ person }: any) => person)).toEqual(
      rows.map(({ person }) => person),
    );

    const changed = await guarded.members.update({
      where: some,
      set: { note: "new" },
    });

    const gone = await guarded.members.delete({ where: some });
    return [changed.length, gone.length, await guarded.members.count()];
  });

  expect(lengths).toEqual([35_000, 35_000, 1]);
}, 30_000);

test("rows the filter for new ones drops are not added", async () => {
  const { r, run } = await setup();
  r.abilities.members
    .filter("create")
    .by(({ entities }: any) => entities.filter((m: any) => m.person < 10));

  const add = (...people: number[]) =>
    outcomeOf(
      run(({ guarded }) =>
        guarded.members.insert(people.map((person) => ({ teamId: 2, person }))),
      ),
    );

  expect(await add(8, 11)).toMatchObject({ code: "FORBIDDEN" });
  expect(await add(8, 9)).toMatchObject({
    value: [{ person: 8 }, { person: 9 }],
  });
  expect(await run(({ guarded }) => guarded.members.count())).toBe(3);
});

test("a transaction whose failed statement was swallowed fails", async () => {
  const { announced, run } = await setup();
  const outcome = await outcomeOf(
    run(({ transaction }) =>
      transaction(async ({ guarded, tx }: any) => {
        await guarded.members.insert({ teamId: 2, person: 8 });
        await tx.execute(sql`select 1 / 0`).catch(() => {});
        return "done";
      }),
    ),
  );

  expect(outcome).toMatchObject({
    message: expect.stringContaining("current transaction is aborted"),
  });
  expect(await run(({ guarded }) => guarded.members.count())).toBe(1);
  expect(announced()).toEqual([]);
});

test("a write a nested transaction still runs is undone with it", async () => {
  const { run } = await setup();
  let late: Promise<unknown> | undefined;
  await run(({ transaction }) =>
    transaction(async ({ transaction }: any) => {
      await transaction(async ({ guarded }: any) => {
        late = outcomeOf(guarded.members.insert({ teamId: 2, person: 8 }));
        throw new Error("undo");
      }).catch(() => {});
    }),
  );

  await late;
  expect(await run(({ guarded }) => guarded.members.count())).toBe(1);
});
