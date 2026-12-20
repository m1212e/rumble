// An app shaped like a Model UN conference tool (CHASE): conferences with
// members in roles, committees, speakers lists and notes. Rules reach rows
// through several relations, the way the apps write them.
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import { Pool } from "pg";
import { rumble } from "../../lib/ts";

const url =
  process.env.DATABASE_URL ??
  "postgresql://postgres:postgres@localhost:5432/postgres";

let counter = 0;

export const MACHINE_TOKEN = "machine-secret";

type Ctx = { userId?: string; machine?: boolean };

/** The tables of one fixture, in their own Postgres schema. */
function tables(name: string) {
  const s = pg.pgSchema(name);
  const conferences = s.table("conferences", {
    id: pg.text().primaryKey(),
    name: pg.text().notNull(),
  });
  const users = s.table("users", {
    id: pg.text().primaryKey(),
    name: pg.text().notNull(),
    // nullable: a hidden nullable column reads null, a non-null one errors
    email: pg.text(),
  });
  const members = s.table("members", {
    id: pg.text().primaryKey(),
    conferenceId: pg.text().notNull(),
    userId: pg.text().notNull(),
    role: pg.text().notNull(),
  });
  const committees = s.table("committees", {
    id: pg.text().primaryKey(),
    name: pg.text().notNull(),
    conferenceId: pg.text().notNull(),
  });
  const speakers = s.table("speakers", {
    id: pg.text().primaryKey(),
    committeeId: pg.text().notNull(),
    userId: pg.text().notNull(),
    position: pg.integer().notNull(),
  });
  const notes = s.table("notes", {
    id: pg.text().primaryKey(),
    committeeId: pg.text().notNull(),
    authorId: pg.text().notNull(),
    text: pg.text().notNull(),
    private: pg.boolean().notNull(),
  });
  const relations = defineRelations(
    { conferences, users, members, committees, speakers, notes },
    (r) => ({
      conferences: {
        members: r.many.members({
          from: r.conferences.id,
          to: r.members.conferenceId,
        }),
        committees: r.many.committees({
          from: r.conferences.id,
          to: r.committees.conferenceId,
        }),
      },
      users: {
        memberships: r.many.members({
          from: r.users.id,
          to: r.members.userId,
        }),
      },
      members: {
        conference: r.one.conferences({
          from: r.members.conferenceId,
          to: r.conferences.id,
        }),
        user: r.one.users({ from: r.members.userId, to: r.users.id }),
      },
      committees: {
        conference: r.one.conferences({
          from: r.committees.conferenceId,
          to: r.conferences.id,
        }),
        speakers: r.many.speakers({
          from: r.committees.id,
          to: r.speakers.committeeId,
        }),
        notes: r.many.notes({ from: r.committees.id, to: r.notes.committeeId }),
      },
      speakers: {
        committee: r.one.committees({
          from: r.speakers.committeeId,
          to: r.committees.id,
        }),
        user: r.one.users({ from: r.speakers.userId, to: r.users.id }),
      },
      notes: {
        committee: r.one.committees({
          from: r.notes.committeeId,
          to: r.committees.id,
        }),
        author: r.one.users({ from: r.notes.authorId, to: r.users.id }),
      },
    }),
  );
  return {
    schema: { conferences, users, members, committees, speakers, notes },
    relations,
  };
}

const ddl = (n: string) => `
  create table ${n}.conferences (id text primary key, name text not null);
  create table ${n}.users (id text primary key, name text not null, email text);
  create table ${n}.members (id text primary key, "conferenceId" text not null references ${n}.conferences(id), "userId" text not null references ${n}.users(id), role text not null);
  create table ${n}.committees (id text primary key, name text not null, "conferenceId" text not null references ${n}.conferences(id));
  create table ${n}.speakers (id text primary key, "committeeId" text not null references ${n}.committees(id), "userId" text not null references ${n}.users(id), position int not null);
  create table ${n}.notes (id text primary key, "committeeId" text not null references ${n}.committees(id), "authorId" text not null references ${n}.users(id), text text not null, private boolean not null);
  create index on ${n}.members ("conferenceId"); create index on ${n}.members ("userId");
  create index on ${n}.committees ("conferenceId"); create index on ${n}.speakers ("committeeId");
  create index on ${n}.notes ("committeeId");`;

/**
 * Seeds `conferences` conferences of `perConference` members each (the
 * first one of each is its admin), 5 committees per conference, and a few
 * notes per committee, half of them private.
 */
async function seed(
  pool: Pool,
  n: string,
  conferences: number,
  perConference: number,
) {
  const values = (rows: unknown[][]) =>
    rows
      .map(
        (r) =>
          `(${r.map((v) => (typeof v === "string" ? `'${v}'` : String(v))).join(", ")})`,
      )
      .join(", ");
  const confs: unknown[][] = [];
  const users: unknown[][] = [];
  const members: unknown[][] = [];
  const committees: unknown[][] = [];
  const notes: unknown[][] = [];
  for (let c = 0; c < conferences; c++) {
    confs.push([`conf-${c}`, `Conference ${c}`]);
    for (let u = 0; u < perConference; u++) {
      const id = `user-${c}-${u}`;
      users.push([id, `User ${c}/${u}`, `${id}@example.com`]);
      members.push([
        `m-${c}-${u}`,
        `conf-${c}`,
        id,
        u === 0 ? "ADMIN" : u < 6 ? "CHAIR" : "DELEGATE",
      ]);
    }
    for (let k = 0; k < 5; k++) {
      committees.push([`com-${c}-${k}`, `Committee ${c}/${k}`, `conf-${c}`]);
      for (let i = 0; i < 4; i++)
        notes.push([
          `note-${c}-${k}-${i}`,
          `com-${c}-${k}`,
          `user-${c}-${i + 1}`,
          `note ${i}`,
          i % 2 === 0,
        ]);
    }
  }
  await pool.query(`
    insert into ${n}.conferences values ${values(confs)};
    insert into ${n}.users values ${values(users)};
    insert into ${n}.members values ${values(members)};
    insert into ${n}.committees values ${values(committees)};
    insert into ${n}.notes values ${values(notes)};
    analyze;`);
}

/** Every statement the engine and drizzle send, for counting and EXPLAIN. */
function recordStatements(pool: Pool) {
  const statements: string[] = [];
  const values: unknown[][] = [];
  pool.on("connect", (client) => {
    const query = client.query.bind(client) as (...a: unknown[]) => unknown;
    (client as any).query = (...a: unknown[]) => {
      const q = a[0] as string | { text?: string; values?: unknown[] };
      const text = typeof q === "string" ? q : q?.text;
      if (text) {
        statements.push(text);
        values.push((Array.isArray(a[1]) ? a[1] : (q as any)?.values) ?? []);
      }
      return query(...a);
    };
  });
  return { statements, values };
}

export async function conferenceApp(
  options: { conferences?: number; perConference?: number; max?: number } = {},
) {
  const name = `rumble_conf_${process.pid}_${counter++}`;
  const pool = new Pool({
    connectionString: url,
    max: options.max ?? 10,
    idleTimeoutMillis: 100,
    allowExitOnIdle: true,
  });
  const { statements, values } = recordStatements(pool);
  await pool.query(
    `drop schema if exists ${name} cascade; create schema ${name};`,
  );
  await pool.query(ddl(name));
  await seed(pool, name, options.conferences ?? 3, options.perConference ?? 40);
  statements.length = 0;
  values.length = 0;
  const { schema, relations } = tables(name);
  const db = drizzle({ client: pool, relations });

  let contexts = 0;
  const r = await rumble({
    db,
    context: (request): Ctx => {
      contexts++;
      const auth = request.headers.get("authorization") ?? "";
      if (auth === `Bearer ${MACHINE_TOKEN}`) return { machine: true };
      return { userId: auth.replace(/^Bearer /, "") || undefined };
    },
  });
  const ab = r.abilityBuilder;
  // servers with the machine token read everything
  const machine = ({ machine }: Ctx) =>
    machine ? ("allow" as const) : undefined;
  for (const t of [
    "conferences",
    "users",
    "members",
    "committees",
    "speakers",
    "notes",
  ] as const)
    ab[t].allow("read").when(machine);

  // a conference and what hangs off it: for its members only
  ab.conferences
    .allow("read")
    .when(({ userId }: Ctx) =>
      userId
        ? { where: (c) => c.members.some((m) => m.userId.eq(userId)) }
        : undefined,
    );
  ab.committees.allow("read").when(({ userId }: Ctx) =>
    userId
      ? {
          where: (c) => c.conference.members.some((m) => m.userId.eq(userId)),
        }
      : undefined,
  );
  ab.members.allow("read").when(({ userId }: Ctx) =>
    userId
      ? {
          where: (m) => m.conference.members.some((o) => o.userId.eq(userId)),
        }
      : undefined,
  );
  ab.speakers.allow("read").when(({ userId }: Ctx) =>
    userId
      ? {
          where: (s) =>
            s.committee.conference.members.some((m) => m.userId.eq(userId)),
        }
      : undefined,
  );
  // chairs and admins run the speakers list
  ab.speakers.allow(["create", "delete"]).when(({ userId }: Ctx) =>
    userId
      ? {
          where: (s) =>
            s.committee.conference.members.some((m) =>
              m.userId.eq(userId).and(m.role.ne("DELEGATE")),
            ),
        }
      : undefined,
  );
  // notes: public ones for the conference, private ones for their author
  ab.notes.allow("read").when(({ userId }: Ctx) =>
    userId
      ? {
          where: (n) =>
            n.committee.conference.members
              .some((m) => m.userId.eq(userId))
              .and(n.private.eq(false).or(n.authorId.eq(userId))),
        }
      : undefined,
  );
  // people: names for everyone sharing a conference, the email for yourself
  ab.users.allow("read").when(({ userId }: Ctx) =>
    userId
      ? {
          where: (u) =>
            u.memberships.some((m) =>
              m.conference.members.some((o) => o.userId.eq(userId)),
            ),
          columns: ["id", "name"],
        }
      : undefined,
  );
  ab.users
    .allow("read")
    .when(({ userId }: Ctx) =>
      userId ? { where: (u) => u.id.eq(userId) } : undefined,
    );

  for (const t of [
    "conferences",
    "users",
    "members",
    "committees",
    "speakers",
    "notes",
  ] as const) {
    r.implementObject({ table: t });
    r.implementQuery({ table: t });
  }
  r.mutationField("addSpeaker", {
    type: "String!",
    args: { committeeId: "String!", userId: "String!" },
    resolve: async (_root, args, _ctx, { db: tools }) => {
      const id = crypto.randomUUID();
      await tools.speakers.insert({
        id,
        committeeId: args.committeeId,
        userId: args.userId,
        position: Date.now() % 1_000_000,
      });
      return id;
    },
  });

  return {
    r,
    db,
    schema,
    pool,
    statements,
    /** The parameters of each recorded statement. */
    values,
    contexts: () => contexts,
    async close() {
      await pool.query(`drop schema if exists ${name} cascade`);
      await pool.end();
    },
  };
}
