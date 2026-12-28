// Rules that take the caller from an AsyncLocalStorage of the app, as many
// server frameworks offer it.
import { expect, test } from "bun:test";
import { AsyncLocalStorage } from "node:async_hooks";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const notes = pg.pgTable("notes", {
  id: pg.integer().primaryKey(),
  owner: pg.text().notNull(),
});

const USERS = Array.from({ length: 30 }, (_, i) => `user${i}`);

/**
 * What each user reads when all ask at once, with one note per user and a rule
 * that grants the own one. `caller` says how the rule learns who asks.
 */
async function readAtOnce(caller: "context" | "storage") {
  const db = await makeDBForTest(
    `create table notes (id integer primary key, owner text not null);
     insert into notes select i + 1, 'user' || i from generate_series(0, 29) i;`,
    defineRelations({ notes }, () => ({})),
  );

  const storage = new AsyncLocalStorage<string>();
  const r = await rumble({
    db,
    context: (request: Request) => ({ user: request.headers.get("user")! }),
  });

  r.abilities.notes.allow("read").when(({ context }) => ({
    where: {
      owner: caller === "context" ? context.user : `${storage.getStore()}`,
    },
  }));
  r.implementObject({ table: "notes" });
  r.implementQuery({ table: "notes" });

  const answers = await Promise.all(
    USERS.map((user) =>
      storage.run(user, async () => {
        const response = await r.handle(
          new Request("http://localhost/graphql", {
            method: "POST",
            headers: { "content-type": "application/json", user },
            body: JSON.stringify({ query: "{ notes { owner } }" }),
          }),
        );

        return ((await response.json()) as any).data.notes;
      }),
    ),
  );

  return answers.map((rows: any[]) => rows.map((row) => row.owner));
}

const own = USERS.map((user) => [user]);

test("requests at the same time each get the rows of their context", async () => {
  expect(await readAtOnce("context")).toEqual(own);
});

// Today rules may run in the async context of another request, so callers
// read each other's rows.
test.failing("requests at the same time each get the rows of their storage", async () => {
  expect(await readAtOnce("storage")).toEqual(own);
});
