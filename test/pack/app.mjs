// A plain Node consumer of the packed package.
import { RumbleError, rumble, WEBSOCKET_PROTOCOL } from "@m1212e/rumble";
import { serve } from "crossws/server";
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
r.abilities.person.allow("read");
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
if (body.data?.person?.name !== "Ada") {
  throw new Error(`unexpected answer ${JSON.stringify(body)}`);
}

// served by crossws; a subscription stops with its client, over SSE and
// over a WebSocket
const server = serve({
  port: 0,
  silent: true,
  fetch: r.handle,
  websocket: r.websocketHooks,
});

await server.ready();

const post = (query, init) =>
  fetch(new URL("/graphql", server.url), {
    method: "POST",
    headers: {
      "content-type": "application/json",
      accept: "text/event-stream, application/json",
    },
    body: JSON.stringify({ query }),
    ...init,
  });

const served = await (await post('{ person(id: "p1") { name } }')).text();
if (!served.includes("Ada")) {
  throw new Error(`unexpected answer ${served}`);
}

const abort = new AbortController();
const events = await post('subscription { person(id: "p1") { name } }', {
  signal: abort.signal,
});

const reader = events.body.getReader();
for (let read = ""; !read.includes("Ada"); ) {
  read += new TextDecoder().decode((await reader.read()).value);
}

if (r.activeSubscriptions() !== 1) {
  throw new Error("no subscription");
}

abort.abort();

const stopped = async () => {
  for (let i = 0; r.activeSubscriptions() > 0; i++) {
    if (i > 100) {
      throw new Error("the subscription outlived its client");
    }

    await new Promise((done) => setTimeout(done, 20));
  }
};

await stopped();

const socket = new WebSocket(
  new URL("/graphql", server.url.replace("http", "ws")),
  WEBSOCKET_PROTOCOL,
);

const row = await new Promise((resolve, reject) => {
  setTimeout(() => reject(new Error("no answer over the WebSocket")), 5000);
  socket.onerror = () => reject(new Error("the WebSocket failed"));
  socket.onopen = () => socket.send('{"type":"connection_init"}');

  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data);
    if (message.type === "connection_ack") {
      socket.send(
        JSON.stringify({
          id: "1",
          type: "subscribe",
          payload: { query: 'subscription { person(id: "p1") { name } }' },
        }),
      );
    } else {
      resolve(message);
    }
  };
});

if (row.payload?.data?.person?.name !== "Ada") {
  throw new Error(`unexpected message ${JSON.stringify(row)}`);
}

if (r.activeSubscriptions() !== 1) {
  throw new Error("no subscription");
}

socket.close();
await stopped();
await server.close(true);

// the docs pages' files ship in the package
const page = await r.handle(
  new Request("http://localhost/graphql/_assets/graphiql.js"),
);

if (page.status !== 200) {
  throw new Error(`graphiql.js: ${page.status}`);
}

// a typed client, importing its runtime from the package (checked by app.ts)
await r.clientCreator({
  outputPath: "./generated",
  apiUrl: "http://localhost/graphql",
});

// one class, whichever way it is imported
const { RumbleError: AloneError } = await import("@m1212e/rumble/error");
if (AloneError !== RumbleError) {
  throw new Error("two error classes");
}

const runtime = await import("@m1212e/rumble/client");
if (typeof runtime.makeSubscription !== "function") {
  throw new Error("client runtime");
}

console.log("node ok", JSON.stringify(body));
await pool.query("drop schema rumble_pack cascade");
await pool.end();
