// A plain Node consumer of the packed package.
import { once } from "node:events";
import { createServer } from "node:http";
import { rumble } from "@m1212e/rumble";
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
// served by Node's http server; a subscription stops with its client
const server = createServer(r.handleNode).listen(0);
await once(server, "listening");
const post = (query, init) =>
  fetch(`http://localhost:${server.address().port}/graphql`, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      accept: "text/event-stream, application/json",
    },
    body: JSON.stringify({ query }),
    ...init,
  });
const served = await (await post('{ person(id: "p1") { name } }')).text();
if (!served.includes("Ada")) throw new Error(`unexpected answer ${served}`);
const abort = new AbortController();
const events = await post('subscription { person(id: "p1") { name } }', {
  signal: abort.signal,
});
await events.body.getReader().read();
if (r.activeSubscriptions() !== 1) throw new Error("no subscription");
abort.abort();
for (let i = 0; r.activeSubscriptions() > 0; i++) {
  if (i > 100) throw new Error("the subscription outlived its client");
  await new Promise((done) => setTimeout(done, 20));
}
server.close();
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
const runtime = await import("@m1212e/rumble/client");
if (typeof runtime.makeSubscription !== "function")
  throw new Error("client runtime");
console.log("node ok", JSON.stringify(body));
await pool.query("drop schema rumble_pack cascade");
await pool.end();
