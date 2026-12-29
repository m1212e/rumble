// The README's first steps work as written.
import { expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { peerDependencies } from "../package.json";
import { makeDBForTest } from "./db/db";

const readme = await Bun.file(`${import.meta.dir}/../README.md`).text();

test("the install command names the Drizzle version rumble needs", () => {
  const install = readme.match(/^(bun add|npm i) @m1212e.*$/gm)!;
  const drizzle = `drizzle-orm@${peerDependencies["drizzle-orm"]}`;
  expect(install).toHaveLength(2);
  expect(install.every((line) => line.includes(` ${drizzle} `))).toBe(true);
});

const users = pg.pgTable("users", {
  id: pg.text().primaryKey(),
  firstName: pg.text().notNull(),
  lastName: pg.text().notNull(),
});

const posts = pg.pgTable("posts", {
  id: pg.text().primaryKey(),
  title: pg.text().notNull(),
  published: pg.boolean().notNull(),
  ownerId: pg.text().notNull(),
});

/**
 * Runs the first TypeScript example with `given` instead of its imports, and
 * returns what it passes to `serve`.
 */
async function firstExample(given: Record<string, unknown>) {
  const [, example] = readme.match(/## TypeScript\n.*?```ts\n(.*?)```/s)!;
  const code = new Bun.Transpiler({ loader: "ts" })
    .transformSync(example!.replace(/^import .*$/gm, ""))
    .replaceAll("export {};", "");

  let served: any;
  const names = [...Object.keys(given), "serve"];
  const values = [...Object.values(given), (it: any) => (served = it)];
  const AsyncFunction = (async () => {}).constructor as FunctionConstructor;
  await new AsyncFunction(...names, code)(...values);
  return served;
}

test("the first example runs", async () => {
  const relations = defineRelations({ users, posts });
  const db = await makeDBForTest(
    `create table users (id text primary key, "firstName" text not null, "lastName" text not null);
     create table posts (id text primary key, title text not null, published boolean not null, "ownerId" text not null);
     insert into users values ('u1', 'Ada', 'Lovelace');
     insert into posts values ('p1', 'Draft', false, 'u1'), ('p2', 'Other', false, 'u2');`,
    relations,
  );

  const { fetch } = await firstExample({
    drizzle: () => db,
    rumble,
    pool: undefined,
    relations,
    userFrom: () => "u1",
  });

  const query = `mutation { rename(id: "u1", name: "Augusta") { fullName } }`;
  const post = (query: string) =>
    fetch(
      new Request("http://localhost/graphql", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ query }),
      }),
    ).then((response: Response) => response.json());

  expect(await post(query)).toEqual({
    data: { rename: { fullName: "Augusta Lovelace" } },
  });

  expect(await post("{ users { id } postsCount }")).toEqual({
    data: { users: [{ id: "u1" }], postsCount: 1 },
  });
});
