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
  r.abilityBuilder.project.allow("read");

  r.abilityBuilder.member
    .allow(["read", "update"])
    .when((_ctx, m) => m.role.ne("owner"));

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
