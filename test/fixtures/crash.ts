// Crashes the engine with a driver that answers with too many columns, which
// ends the process. With the argument `stays`, where a process can't be ended:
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

const exit = process.exit;
if (process.argv[2] === "stays") {
  process.exit = undefined as any;
}

process.on("uncaughtException", () => console.log("uncaught"));

const r = await rumble({
  onError: (message) => console.log(message.split("\n")[0]),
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
exit(0);
