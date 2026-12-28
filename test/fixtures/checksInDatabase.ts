// Reads and then updates a row on a pool with one connection, where the filter
// or the rule for reads asks the database itself. Prints what the calls came
// to, or "hangs".
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import { Pool } from "pg";
import { rumble } from "../../lib/ts";
import { callers } from "../guardedWrites";

const jobs = pg.pgTable("checked_jobs", {
  id: pg.integer().primaryKey(),
  note: pg.text(),
});

async function run(asking: "filter" | "rule") {
  // the table belongs to the connection, which stays open
  const pool = new Pool({
    connectionString: process.env.DATABASE_URL,
    max: 1,
    idleTimeoutMillis: 0,
  });

  await pool.query(`
    create temp table checked_jobs (id int primary key, note text);
    insert into checked_jobs values (1, 'old');
  `);

  const relations = defineRelations({ jobs }, () => ({}));
  const db = drizzle({ client: pool, relations });
  const known = async () => (await db.select().from(jobs)).map(({ id }) => id);

  const r: any = await rumble({ db });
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
  return {
    read: await finished(
      as({}, ({ guarded }) => guarded.jobs.findFirst({ where })),
    ),
    written: await finished(
      as({}, ({ guarded }) =>
        guarded.jobs.updateOne({ where, set: { note: "new" } }),
      ),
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
