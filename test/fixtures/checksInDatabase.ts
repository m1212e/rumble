// Reads a row and then updates several at once, on a pool with fewer connections
// than updates, where the filter or the rule for reads asks the database itself.
// The changes go out over the same pool.
// Prints what the calls came to, or "hangs".
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { postgresPubSub, rumble } from "../../lib/ts";
import { makeDBForTest } from "../db/db";
import { callers } from "../guardedWrites";

const jobs = pg.pgTable("checked_jobs", {
  id: pg.integer().primaryKey(),
  note: pg.text(),
});

async function run(asking: "filter" | "rule") {
  const relations = defineRelations({ jobs }, () => ({}));
  const db = await makeDBForTest(
    `create table checked_jobs (id int primary key, note text);
     insert into checked_jobs select id, 'old' from generate_series(1, 5) id;`,
    relations,
    { max: 3 },
  );

  const known = async () => (await db.select().from(jobs)).map(({ id }) => id);

  const pubsub = postgresPubSub(db.$client as any);
  const r: any = await rumble({ db, pubsub });
  r.abilities.jobs.allow("update");
  if (asking === "filter") {
    r.abilities.jobs.allow("read");
    r.abilities.jobs
      .filter("read")
      .prefetch(known)
      .by(({ entities, prefetched }: any) =>
        entities.filter(({ id }: { id: number }) => prefetched.includes(id)),
      );
  } else {
    r.abilities.jobs
      .allow("read")
      .when(async () => ({ where: { id: { in: await known() } } }));
  }

  r.implementObject({ table: "jobs" });
  r.implementQuery({ table: "jobs" });

  const as = callers(r);
  const where = { id: 1 };
  const change =
    (id: number) =>
    ({ guarded }: any) =>
      guarded.jobs.updateOne({ where: { id }, set: { note: "new" } });

  return {
    read: await finished(
      as({}, ({ guarded }) => guarded.jobs.findFirst({ where })),
    ),
    written: await finished(
      Promise.all([1, 2, 3, 4].map((id) => as({}, change(id)))),
    ),
    inTransaction: await finished(
      as({}, ({ transaction }) => transaction(change(5))),
    ),
  };
}

const finished = (call: Promise<unknown>) =>
  Promise.race([
    call,
    new Promise((resolve) => setTimeout(resolve, 3000, "hangs")),
  ]);

const [filter, rule] = await Promise.all([run("filter"), run("rule")]);
console.log(JSON.stringify({ filter, rule }));
process.exit(0);
