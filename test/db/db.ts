// A seeded Postgres schema per call, with the same seed as the SQLite
// fixture of the TS package. Needs DATABASE_URL.
import { drizzle } from "drizzle-orm/node-postgres";
import { seed } from "drizzle-seed";
import { Pool } from "pg";
import { relations } from "./relations";
import * as schema from "./schema";
import { recordStatements } from "./statements";

const url =
  process.env.DATABASE_URL ??
  "postgresql://postgres:postgres@localhost:5432/postgres";

let counter = 0;
const admin = new Pool({ connectionString: url, max: 2 });
const pools: Pool[] = [];

/**
 * Drops the schemas of test runs that are over (they pile up otherwise).
 */
async function dropStaleSchemas() {
  const { rows } = await admin.query<{ nspname: string }>(
    "select nspname from pg_namespace where nspname like 'rumble_test_%'",
  );

  const alive = (pid: number) => {
    try {
      process.kill(pid, 0);
      return true;
    } catch {
      return false;
    }
  };

  for (const { nspname } of rows) {
    const pid = Number(nspname.split("_")[2]);
    if (pid !== process.pid && !alive(pid)) {
      await admin.query(`drop schema if exists ${nspname} cascade`);
    }
  }
}

/**
 * Search needs pg_trgm. The engine installs it where it is missing, into the
 * first schema of its connection, which is the schema of a single test here:
 * the others would not find it, and it would go with that schema.
 */
async function prepareDatabase() {
  await dropStaleSchemas();
  await admin.query("create extension if not exists pg_trgm schema public");
}

const prepared = prepareDatabase();

export async function makeSeededDBInstanceForTest() {
  await prepared;

  const name = `rumble_test_${process.pid}_${counter++}`;
  await admin.query(
    `drop schema if exists ${name} cascade; create schema ${name}`,
  );

  const pool = new Pool({
    connectionString: url,
    max: 4,
    idleTimeoutMillis: 100,
    allowExitOnIdle: true,
    options: `-c search_path=${name},public`,
  });

  pools.push(pool);

  const { statements } = recordStatements(pool);
  await pool.query(schema.ddl);

  const db = drizzle({ client: pool, relations });

  await seed(db, { users: schema.users }, { count: 200 }).refine((r) => ({
    users: {
      columns: {
        id: r.uuid(),
        firstName: r.firstName(),
        lastName: r.lastName(),
        email: r.email(),
      },
    },
  }));

  const users = await db.query.users.findMany();

  await seed(db, { posts: schema.posts }, { count: 200 }).refine((r) => ({
    posts: {
      columns: {
        id: r.uuid(),
        title: r.jobTitle(),
        text: r.loremIpsum(),
        ownerId: r.valuesFromArray({ values: users.map((u) => u.id) }),
      },
    },
  }));

  const posts = await db.query.posts.findMany();

  await seed(db, { comments: schema.comments }, { count: 200 }).refine((r) => ({
    comments: {
      columns: {
        id: r.uuid(),
        text: r.loremIpsum(),
        published: r.boolean(),
        someNumber: r.int(),
        postId: r.valuesFromArray({ values: posts.map((u) => u.id) }),
        ownerId: r.valuesFromArray({ values: users.map((u) => u.id) }),
      },
    },
  }));

  const comments = await db.query.comments.findMany();

  return { db, data: { users, posts, comments }, schema, statements };
}

export type DB = Awaited<ReturnType<typeof makeSeededDBInstanceForTest>>["db"];

/**
 * An empty Postgres schema with the given DDL, for tests with their own tables,
 * and the statements sent to it.
 */
export async function makeDBForTest<R extends Record<string, any>>(
  ddl: string,
  relations: R,
  { max = 4 } = {},
) {
  await prepared;

  const name = `rumble_test_${process.pid}_${counter++}`;
  await admin.query(
    `drop schema if exists ${name} cascade; create schema ${name}`,
  );

  const pool = new Pool({
    connectionString: url,
    max,
    idleTimeoutMillis: 100,
    allowExitOnIdle: true,
    options: `-c search_path=${name},public`,
  });

  pools.push(pool);
  const { statements } = recordStatements(pool);
  await pool.query(ddl);
  return Object.assign(drizzle({ client: pool, relations }), { statements });
}
