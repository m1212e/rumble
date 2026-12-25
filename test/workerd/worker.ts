// A Cloudflare Worker serving rumble, run by run.sh in workerd against the
// local Postgres: checks that the engine loads and answers on the edge.
import { drizzle } from "drizzle-orm/node-postgres";
import { Pool } from "pg";
import { rumble } from "../../lib/ts";
import { relations } from "../db/relations";

type Env = { DATABASE_URL: string };

export default {
  async fetch(request: Request, env: Env) {
    const pool = new Pool({ connectionString: env.DATABASE_URL, max: 1 });
    const db = drizzle({ client: pool, relations });
    const r = await rumble({ db, rest: true });
    r.abilities.users.allow("read");
    r.abilities.posts.allow("read");
    r.implementObject({ table: "users", refName: "User" });
    r.implementObject({ table: "posts", refName: "Post" });
    r.implementQuery({ table: "users" });
    r.implementQuery({ table: "posts" });

    // workerd refuses code built from strings, which this must not need
    r.subscriptionField("tick", {
      type: "Int",
      subscribe: async function* () {
        yield 1;
      },
    });

    try {
      return await r.handle(request);
    } finally {
      await pool.end();
    }
  },
};
