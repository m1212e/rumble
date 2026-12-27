import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

// Tables keyed by several columns (primaryKey({ columns })).

const project = pg.pgTable("project", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
});

const member = pg.pgTable(
  "member",
  {
    projectId: pg.text().notNull(),
    userName: pg.text().notNull(),
    role: pg.text().notNull(),
  },
  (t) => [pg.primaryKey({ columns: [t.projectId, t.userName] })],
);

const relations = defineRelations({ project, member }, (r) => ({
  project: {
    members: r.many.member({ from: r.project.id, to: r.member.projectId }),
  },
  member: {
    project: r.one.project({
      from: r.member.projectId,
      to: r.project.id,
      optional: false,
    }),
  },
}));

const DDL = `
  create table project (id text primary key, name text not null);
  create table member ("projectId" text not null, "userName" text not null, role text not null, primary key ("projectId", "userName"));
  insert into project values ('p1', 'Apollo'), ('p2', 'Gemini');
  insert into member values ('p1', 'ada', 'owner'), ('p1', 'bob', 'dev'), ('p2', 'ada', 'dev');
`;

describe("composite primary keys", async () => {
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({ db, rest: true });
  r.abilities.project.allow("read");

  r.abilities.member
    .allow(["read", "update"])
    .when(({ fields: m }) => m.role.ne("owner"));

  r.implementObject({ table: "project" });
  r.implementObject({ table: "member" });
  r.implementQuery({ table: "project" });
  r.implementQuery({ table: "member" });

  r.mutationField("promote", {
    type: "Int",
    args: { projectId: "String", userName: "String" },
    resolve: async ({ args, guarded: tools }) =>
      (
        await tools.member.update({
          where: (m) =>
            m.projectId.eq(args.projectId).and(m.userName.eq(args.userName)),
          set: { role: "lead" },
        })
      ).length,
  });

  const run = (query: string) => r.execute({ query }, {}) as Promise<any>;

  test("the single query takes every key column", async () => {
    const res = await run(
      `{ member(projectId: "p1", userName: "bob") { role project { name } } }`,
    );

    expect(res).toEqual({
      data: { member: { role: "dev", project: { name: "Apollo" } } },
    });

    expect(
      (await run(`{ member(projectId: "p1", userName: "ada") { role } }`))
        .errors[0].message,
    ).toBe("member not found");
  });

  test("relations and writes work by all key columns", async () => {
    const res = await run(
      `{ projects(orderBy: { id: asc }) { id members(orderBy: { userName: asc }) { userName } } }`,
    );

    expect(res.data.projects).toEqual([
      { id: "p1", members: [{ userName: "bob" }] },
      { id: "p2", members: [{ userName: "ada" }] },
    ]);

    expect(
      (await run(`mutation { promote(projectId: "p2", userName: "ada") }`)).data
        .promote,
    ).toBe(1);

    expect(
      (await run(`{ member(projectId: "p2", userName: "ada") { role } }`)).data
        .member.role,
    ).toBe("lead");
  });

  test("REST puts every key column in the path", async () => {
    const res = await r.handle(
      new Request("http://localhost/api/member/p1/bob"),
    );

    expect(await res.json()).toEqual({
      projectId: "p1",
      userName: "bob",
      role: "dev",
      project: { id: "p1" },
    });
  });
});

// A relation over both columns of the key, in another order on each side.

const task = pg.pgTable("task", {
  id: pg.integer().primaryKey(),
  title: pg.text().notNull(),
  project: pg.text(),
  assignee: pg.text(),
});

const joined = defineRelations({ member, task }, (r) => ({
  member: {
    tasks: r.many.task({
      from: [r.member.userName, r.member.projectId],
      to: [r.task.assignee, r.task.project],
    }),
  },
  task: {
    member: r.one.member({
      from: [r.task.project, r.task.assignee],
      to: [r.member.projectId, r.member.userName],
    }),
  },
}));

const TASKS = `
  create table member ("projectId" text not null, "userName" text not null, role text not null, primary key ("projectId", "userName"));
  create table task (id int primary key, title text not null, project text, assignee text,
    foreign key (project, assignee) references member ("projectId", "userName"));
  insert into member values ('p1', 'ada', 'owner'), ('p1', 'bob', 'dev'), ('p2', 'ada', 'dev');
  insert into task values (1, 'one', 'p1', 'ada'), (2, 'two', 'p1', 'ada'), (3, 'three', 'p2', 'ada'), (4, 'four', 'p1', null);
`;

/**
 * The same API twice: read with one statement, and level by level, which an
 * application filter asks for.
 */
describe.each([
  { read: "with one statement", filtered: false },
  { read: "level by level", filtered: true },
])("relations over several columns, read $read", async ({ filtered }) => {
  const db = await makeDBForTest(TASKS, joined);
  const r = await rumble({ db });
  r.abilities.member.allow("read").when(({ fields: m }) => m.role.ne("dev"));
  r.abilities.member.allow("read").when({ where: { projectId: "p2" } });
  r.abilities.task.allow(["read", "update"]);

  if (filtered) {
    r.abilities.member.filter("read").by(({ entities }) => entities);
    r.abilities.task.filter("read").by(({ entities }) => entities);
  }

  for (const table of ["member", "task"] as const) {
    r.implementObject({ table });
    r.implementQuery({ table });
  }

  r.mutationField("assign", {
    type: "Int",
    args: { id: "Int", assignee: "String" },
    resolve: async ({ args, guarded }) =>
      (
        await guarded.task.update({
          where: (t) => t.id.eq(args.id),
          set: { assignee: args.assignee },
        })
      ).length,
  });

  const run = async (query: string) => {
    const res = (await r.execute({ query }, {})) as any;
    expect(res.errors).toBeUndefined();
    return res.data;
  };

  test("both directions match every column", async () => {
    expect(
      await run(
        "{ tasks(orderBy: { id: asc }) { id member { projectId userName } } }",
      ),
    ).toEqual({
      tasks: [
        { id: "1", member: { projectId: "p1", userName: "ada" } },
        { id: "2", member: { projectId: "p1", userName: "ada" } },
        { id: "3", member: { projectId: "p2", userName: "ada" } },
        { id: "4", member: null },
      ],
    });

    expect(
      await run(
        "{ members(orderBy: { projectId: asc }) { projectId userName tasks(orderBy: { id: asc }) { id } } }",
      ),
    ).toEqual({
      members: [
        { projectId: "p1", userName: "ada", tasks: [{ id: "1" }, { id: "2" }] },
        { projectId: "p2", userName: "ada", tasks: [{ id: "3" }] },
      ],
    });
  });

  test("filters reach over them", async () => {
    expect(
      await run(`{ tasks(where: { member: { role: { eq: "dev" } } }) { id } }`),
    ).toEqual({ tasks: [{ id: "3" }] });

    expect(
      await run(
        `{ members(where: { tasks: { title: { eq: "two" } } }) { projectId tasks(limit: 1, orderBy: { id: desc }) { id } } }`,
      ),
    ).toEqual({ members: [{ projectId: "p1", tasks: [{ id: "2" }] }] });
  });

  test("subscriptions follow a change of one column", async () => {
    const events = (await r.subscribe(
      {
        query:
          "subscription { members(orderBy: { projectId: asc }) { projectId tasks(orderBy: { id: asc }) { id } } }",
      },
      {},
    )) as AsyncIterableIterator<any>;

    const next = async () => (await events.next()).value.data.members;
    expect((await next())[0].tasks).toEqual([{ id: "1" }, { id: "2" }]);
    await run(`mutation { assign(id: 4, assignee: "ada") }`);
    expect((await next())[0].tasks).toEqual([
      { id: "1" },
      { id: "2" },
      { id: "4" },
    ]);
    await events.return?.();
  });
});
