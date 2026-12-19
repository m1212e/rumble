// A plain Node consumer of the packed package.
import { rumble } from "@m1212e/rumble-next";
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import pgClient from "pg";

const url =
  process.env.DATABASE_URL ??
  "postgres://postgres:postgres@localhost:5432/postgres";
const pool = new pgClient.Pool({
  connectionString: url,
  options: "-c search_path=rumble_pack",
});
await pool.query(`drop schema if exists rumble_pack cascade; create schema rumble_pack;
  create table rumble_pack.person (id text primary key, name text not null);
  insert into rumble_pack.person values ('p1', 'Ada')`);
const person = pg.pgTable("person", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
});
const db = drizzle({ client: pool, relations: defineRelations({ person }) });

const r = await rumble({ db, rest: true, apiDocs: true });
r.abilityBuilder.person.allow("read");
r.implementObject({ table: "person" });
r.implementQuery({ table: "person" });
const res = await r.handle(
  new Request("http://localhost/graphql", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ query: '{ person(id: "p1") { name } }' }),
  }),
);
const body = await res.json();
if (body.data?.person?.name !== "Ada")
  throw new Error(`unexpected answer ${JSON.stringify(body)}`);
// the docs pages' files ship in the package
const page = await r.handle(
  new Request("http://localhost/graphql/_assets/graphiql.js"),
);
if (page.status !== 200) throw new Error(`graphiql.js: ${page.status}`);
// a typed client, importing its runtime from the package (checked by app.ts)
await r.clientCreator({
  outputPath: "./generated",
  apiUrl: "http://localhost/graphql",
});
const runtime = await import("@m1212e/rumble-next/client");
if (typeof runtime.makeLiveQuery !== "function")
  throw new Error("client runtime");
console.log("node ok", JSON.stringify(body));
await pool.query("drop schema rumble_pack cascade");
await pool.end();
