// Reads and writes dates in a process and a database session with time zones
// of their own, and prints what Drizzle, `guarded` and the API say. Set TZ.
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import { Pool } from "pg";
import { rumble } from "../../lib/ts";
import { makeDBForTest } from "../db/db";
import { insideResolver } from "../insideResolver";

const times = pg.pgTable("times", {
  id: pg.integer().primaryKey(),
  at: pg.timestamp(),
  atZone: pg.timestamp({ withTimezone: true }),
  day: pg.date({ mode: "date" }),
  days: pg.date({ mode: "date" }).array(),
});

const relations = defineRelations({ times }, () => ({}));

const { $client } = await makeDBForTest(
  `create table times (id integer primary key, at timestamp, "atZone" timestamptz,
     day date, days date[])`,
  relations,
);

const client = new Pool({
  ...$client.options,
  options: `${$client.options.options} -c TimeZone=Asia/Kathmandu`,
});

const db = drizzle({ client, relations });
const r = await rumble({ db });
r.abilities.times.allow(["read", "create"]);
r.implementObject({ table: "times" });
r.implementQuery({ table: "times" });
const inResolver = insideResolver(r);

// Berlin skips 02:30 that night
const night = new Date("2024-03-31T02:30:00.000Z");
const day = new Date("2024-03-31");
const values = { at: night, atZone: night, day, days: [day] };

await db.insert(times).values({ id: 1, ...values });
await inResolver((guarded) => guarded.times.insert({ id: 2, ...values }));
await client.query(
  `insert into times values
     (3, null, null, '10000-01-01', '{10000-01-01}'),
     (4, null, null, '0044-03-15 BC', '{0044-03-15 BC}')`,
);

const api = await r.execute(
  {
    query: `{ times(orderBy: { id: asc }, limit: 2) { id at atZone day days } }`,
  },
  {},
);

console.log(
  JSON.stringify({
    offset: new Date("2024-03-31T00:00:00Z").getTimezoneOffset(),
    drizzle: await db.select().from(times).orderBy(times.id),
    guarded: await inResolver((guarded) =>
      guarded.times.findMany({ orderBy: { id: "asc" } }),
    ),
    api,
  }),
);

process.exit(0);
