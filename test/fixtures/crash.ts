// Crashes the engine with a driver that answers with too many columns, and
// prints what the requests before, during and after that got.
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import { Client } from "pg";
import { rumble } from "../../lib/ts";

const things = pg.pgTable("things", {
  id: pg.integer().primaryKey(),
  name: pg.text(),
});

const db = drizzle({
  client: new Client(),
  relations: defineRelations({ things }, () => ({})),
});

const query = async (_sql: string, _params: unknown[], returning: boolean) =>
  returning ? [["a", "b", "c"]] : 1;

const r = await rumble({
  db: Object.assign(Object.create(db), {
    query,
    begin: async () => ({ query, release: () => {} }),
  }) as typeof db,
});

r.abilities.things.allow(["read", "create"]);
r.queryField("wait", {
  type: "Int",
  resolve: () => new Promise<number>(() => {}),
});

r.queryField("crash", {
  type: "Int",
  resolve: async ({ guarded }) => {
    await guarded.things.insert({ id: 1 });
    return 1;
  },
});

const run = (query: string) =>
  r.execute({ query }, {}).then(
    (result) => JSON.stringify(result),
    (error) => error.message,
  );

const answers = await Promise.all([run("{ wait }"), run("{ crash }")]);
answers.push(await run("{ __typename }"));
console.log(JSON.stringify(answers));
process.exit(0);
