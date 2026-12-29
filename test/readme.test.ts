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

const posts = pg.pgTable("posts", {
  id: pg.text().primaryKey(),
  title: pg.text().notNull(),
});

/**
 * Runs the example of "Getting started" with `given` instead of its imports, and
 * returns what it passes to `serve`.
 */
async function firstExample(given: Record<string, unknown>) {
  const [, example] = readme.match(/## Getting started\n.*?```ts\n(.*?)```/s)!;
  const code = new Bun.Transpiler({ loader: "ts" })
    .transformSync(example!.replace(/^import .*$/gm, ""))
    .replaceAll("export {};", "")
    .replaceAll("export const", "const");

  let served: any;
  const names = [...Object.keys(given), "serve"];
  const values = [...Object.values(given), (it: any) => (served = it)];
  const AsyncFunction = (async () => {}).constructor as FunctionConstructor;
  await new AsyncFunction(...names, code)(...values);
  return served;
}

test("the first example runs", async () => {
  const relations = defineRelations({ posts });
  const db = await makeDBForTest(
    `create table posts (id text primary key, title text not null);
     insert into posts values ('p1', 'Hello world');`,
    relations,
  );

  const { fetch } = await firstExample({
    drizzle: () => db,
    rumble,
    relations,
  });

  const post = (query: string) =>
    fetch(
      new Request("http://localhost/graphql", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ query }),
      }),
    ).then((response: Response) => response.json());

  expect(await post(`{ posts { title } post(id: "p1") { title } }`)).toEqual({
    data: {
      posts: [{ title: "Hello world" }],
      post: { title: "Hello world" },
    },
  });
});
