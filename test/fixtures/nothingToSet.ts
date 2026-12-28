// Updates a row with a `set` whose only column is undefined, as a resolver does
// for an argument the client left out. Prints what the row looks like to the
// next request.
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../../lib/ts";
import { makeDBForTest } from "../db/db";
import { callers, outcomeOf } from "../guardedWrites";

const jobs = pg.pgTable("jobs", {
  id: pg.integer().primaryKey(),
  note: pg.text(),
});

const db = await makeDBForTest(
  "create table jobs (id int primary key, note text); insert into jobs values (1, 'old')",
  defineRelations({ jobs }, () => ({})),
);

const r: any = await rumble({ db });
r.abilities.jobs.allow(["read", "update"]);
r.implementObject({ table: "jobs" });
r.implementQuery({ table: "jobs" });

const as = callers(r);
await outcomeOf(
  as({}, ({ guarded }) =>
    guarded.jobs.update({ where: { id: 1 }, set: { note: undefined } }),
  ),
);

const next = await outcomeOf(r.execute({ query: "{ jobs { id note } }" }, {}));
console.log(JSON.stringify(next));
process.exit(0);
