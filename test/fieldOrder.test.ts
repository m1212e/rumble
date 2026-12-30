// The fields of an answer come in the order they were asked for, however long
// each of them takes.
import { expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const users = pg.pgTable("users", {
  id: pg.integer().primaryKey(),
  name: pg.text(),
});

const posts = pg.pgTable("posts", {
  id: pg.integer().primaryKey(),
  authorId: pg.integer("author_id"),
});

const relations = defineRelations({ users, posts }, (r) => ({
  users: { posts: r.many.posts({ from: r.users.id, to: r.posts.authorId }) },
}));

const soon = async <T>(value: T) => {
  await Bun.sleep(3);
  return value;
};

async function instance() {
  const db = await makeDBForTest(
    `create table users (id int primary key, name text);
     create table posts (id int primary key, author_id int);
     insert into users values (1, 'Ada'); insert into posts values (1, 1);`,
    relations,
  );

  const r = await rumble({ db, missingIndexWarnings: false });
  r.abilities.users.allow("read");
  r.abilities.posts.allow("read");
  r.implementObject({
    table: "users",
    fields: (t) => ({
      slow: t.field({ type: "Int", resolve: () => soon(1) }),
      fails: t.field({
        type: "Int",
        nullable: true,
        resolve: async () => {
          await soon(1);
          throw new Error("no");
        },
      }),
    }),
  });

  r.implementObject({ table: "posts" });
  r.implementQuery({ table: "users" });
  r.queryField("slow", { type: "Int", resolve: () => soon(1) });
  r.queryField("fast", { type: "Int", resolve: () => 1 });
  r.queryField("doc", { type: "JSON", resolve: () => ({ b: 1, a: 2 }) });
  return r;
}

const QUERY = `
  { z: slow users { slow fails ...Rest name } fast __typename doc }
  fragment Rest on User { posts { id } again: slow id }`;

const ANSWER =
  '{"z":1,"users":[{"slow":1,"fails":null,"posts":[{"id":"1"}],"again":1,"id":"1","name":"Ada"}],' +
  '"fast":1,"__typename":"Query","doc":{"b":1,"a":2}}';

test("in process", async () => {
  const r = await instance();
  const { data } = await r.execute({ query: QUERY }, {});
  expect(JSON.stringify(data)).toBe(ANSWER);
});

test("over HTTP", async () => {
  const r = await instance();
  const response = await r.handle(
    new Request("http://localhost/graphql", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ query: QUERY }),
    }),
  );

  expect(await response.text()).toContain(ANSWER);
});

test("in a subscription", async () => {
  const r = await instance();
  const query = "subscription { users { slow id fails name } }";
  for await (const { data } of r.subscribe({ query }, {})) {
    expect(JSON.stringify(data)).toBe(
      '{"users":[{"slow":1,"id":"1","fails":null,"name":"Ada"}]}',
    );
    break;
  }
});
