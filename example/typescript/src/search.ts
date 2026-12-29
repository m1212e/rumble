import { rumble } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { db } from "./db/db";

/*

  Fuzzy search, which also finds what is spelled slightly differently. After you started this,
  try the following in GraphiQL:

  {
    users(search: { term: "jon doe" }) { name }
    posts(search: { term: "helo", fields: [title] }) { title }
  }

*/

const r = await rumble({
  db,
  apiDocs: true,
  search: {
    // how similar a match has to be, from 0 to 1. `search: true` uses the default of postgres (0.3)
    threshold: 0.2,
  },
});

r.abilities.users.allow("read");
r.abilities.posts.allow("read");

/*

  By default all text columns of a table are searched. You can choose some of them instead,
  clients can then only pick `fields` from these.

  Columns which the caller may not read on every row are never searched.

*/

r.implementObject({ table: "users", search: { columns: ["name"] } });
r.implementObject({ table: "posts" });

// or turn it off for a table
// r.implementObject({ table: "comments", search: false });

r.implementQuery({ table: "users" });
r.implementQuery({ table: "posts" });

/*

  If your tables grow large, you should add an index for each searched column to your drizzle schema.
  rumble logs a warning if one is missing:

  export const users = pgTable(
    "users_table",
    { ... },
    (table) => [
      index("users_name_trgm")
        .using("gin", sql`${table.name} gin_trgm_ops`)
        .concurrently(),
    ],
  );

  These indexes need the pg_trgm extension. rumble installs it when it starts with `search` enabled.
  Migrations usually run before that, so add this line to the migration, above the indexes:

  CREATE EXTENSION IF NOT EXISTS pg_trgm;

  If the index is not used, take a look at the settings of your database. For SSDs, see
  https://blog.frehi.be/2025/07/28/tuning-postgresql-performance-for-ssd

*/

serve({ port: 3000, fetch: r.handle, websocket: r.websocketHooks });
console.info("Visit http://localhost:3000/graphql");
