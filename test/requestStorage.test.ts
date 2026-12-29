// Rules, resolvers and drivers that take the caller from an AsyncLocalStorage of
// the app, as many server frameworks offer it.
import { expect, test } from "bun:test";
import { AsyncLocalStorage } from "node:async_hooks";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { until } from "./until";

const notes = pg.pgTable("notes", {
  id: pg.integer().primaryKey(),
  owner: pg.text().notNull(),
});

const USERS = Array.from({ length: 30 }, (_, i) => `user${i}`);

/**
 * What each user reads when all ask at once, with one note per user and a rule
 * that grants the own one. `caller` says how the rule learns who asks.
 */
async function readAtOnce(caller: "context" | "storage") {
  const db = await makeDBForTest(
    `create table notes (id integer primary key, owner text not null);
     insert into notes select i + 1, 'user' || i from generate_series(0, 29) i;`,
    defineRelations({ notes }, () => ({})),
  );

  const storage = new AsyncLocalStorage<string>();
  const r = await rumble({
    db,
    context: (request: Request) => ({ user: request.headers.get("user")! }),
  });

  r.abilities.notes.allow("read").when(({ context }) => ({
    where: {
      owner: caller === "context" ? context.user : `${storage.getStore()}`,
    },
  }));
  r.implementObject({ table: "notes" });
  r.implementQuery({ table: "notes" });

  const answers = await Promise.all(
    USERS.map((user) =>
      storage.run(user, async () => {
        const response = await r.handle(
          new Request("http://localhost/graphql", {
            method: "POST",
            headers: { "content-type": "application/json", user },
            body: JSON.stringify({ query: "{ notes { owner } }" }),
          }),
        );

        return ((await response.json()) as any).data.notes;
      }),
    ),
  );

  return answers.map((rows: any[]) => rows.map((row) => row.owner));
}

const own = USERS.map((user) => [user]);

test("requests at the same time each get the rows of their context", async () => {
  expect(await readAtOnce("context")).toEqual(own);
});

test("requests at the same time each get the rows of their storage", async () => {
  expect(await readAtOnce("storage")).toEqual(own);
});

test("resolvers and the events of subscriptions run in the storage of their request", async () => {
  const db = await makeDBForTest(
    "",
    defineRelations({}, () => ({})),
  );

  const storage = new AsyncLocalStorage<string>();
  const ended: unknown[] = [];
  const r = await rumble({ db });
  const pause = () => new Promise((resolve) => setTimeout(resolve, 1));

  r.queryField("me", {
    type: ["String"],
    resolve: async () => {
      const before = `${storage.getStore()}`;
      await pause();
      return [before, `${storage.getStore()}`];
    },
  });

  r.subscriptionField("me", {
    type: "String",
    subscribe: async function* () {
      try {
        for (;;) {
          await pause();
          yield `${storage.getStore()}`;
        }
      } finally {
        ended.push(storage.getStore());
      }
    },
  });

  await Promise.all(
    USERS.map((user) =>
      storage.run(user, async () => {
        const { data } = await r.execute({ query: "{ me }" }, {});
        expect(data).toEqual({ me: [user, user] });

        const seen: unknown[] = [];
        for await (const event of r.subscribe(
          { query: "subscription { me }" },
          {},
        )) {
          seen.push(event.data.me);
          if (seen.length === 3) {
            break;
          }
        }

        expect(seen).toEqual([user, user, user]);
      }),
    ),
  );

  await pause();
  expect(ended.sort()).toEqual([...USERS].sort());
});

/**
 * An API whose `Driver` asks the database of the tenant in the storage, and
 * notes the calls that came without one.
 */
async function tenants() {
  const relations = defineRelations({ notes }, () => ({}));
  const make = (tenant: string) =>
    makeDBForTest(
      `create table notes (id integer primary key, owner text not null);
       insert into notes values (1, '${tenant}');`,
      relations,
    );

  const databases = { red: await make("red"), blue: await make("blue") };
  type Tenant = keyof typeof databases;
  const storage = new AsyncLocalStorage<Tenant>();
  const lost: string[] = [];

  const pool = (call: string) => {
    const tenant = storage.getStore();
    if (!tenant) {
      lost.push(call);
    }

    return databases[tenant ?? "red"].$client as any;
  };

  const run = async (
    client: any,
    text: string,
    values: unknown[],
    returning: boolean,
  ) => {
    const result = await client.query({ text, values, rowMode: "array" });
    return returning ? result.rows : result.rowCount;
  };

  const driver = {
    query: (sql: string, params: unknown[], returning: boolean) =>
      run(pool(sql), sql, params, returning),
    begin: async () => {
      const client = await pool("begin").connect();
      return {
        query: (sql: string, params: unknown[], returning: boolean) => {
          pool(sql);
          return run(client, sql, params, returning);
        },
        release: (failed: boolean) => client.release(failed),
      };
    },
  };

  const db = Object.assign(Object.create(databases.red), driver);
  const r: any = await rumble({ db, subscriptionDebounceMs: 0 } as any);
  r.abilities.notes.allow(["read", "update"]);
  r.implementObject({ table: "notes" });
  r.implementQuery({ table: "notes" });
  r.mutationField("rename", {
    type: "Int",
    args: { owner: "String" },
    resolve: async ({ args, guarded }: any) =>
      (await guarded.notes.update({ where: { id: 1 }, set: args })).length,
  });

  // what the setup asks has no request
  lost.length = 0;

  const as = <T>(tenant: Tenant, f: () => T) => storage.run(tenant, f);
  return { r, databases, as, lost };
}

const TENANTS = ["red", "blue"] as const;

test.each([
  ["equal", () => ""],
  ["different", (i: number) => `n${i}: `],
])(
  "a driver gets each of %s queries in the storage of its request",
  async (_, alias) => {
    const { r, as, lost } = await tenants();
    const answers = await Promise.all(
      Array.from({ length: 100 }, async (_, i) => {
        const tenant = TENANTS[i % 2]!;
        const query = `{ ${alias(i)}notes { owner } }`;
        const { data } = await as(tenant, () => r.execute({ query }, {}));
        return [tenant, Object.values<any>(data)[0]];
      }),
    );

    expect(answers).toEqual(answers.map(([t]) => [t, [{ owner: t }]]));
    expect(lost).toEqual([]);
  },
);

test("a driver gets guarded writes in the storage of their request", async () => {
  const { r, databases, as, lost } = await tenants();
  const query = "mutation ($owner: String!) { rename(owner: $owner) }";
  await Promise.all(
    Array.from({ length: 20 }, (_, i) => {
      const owner = `new ${TENANTS[i % 2]}`;
      return as(TENANTS[i % 2]!, () =>
        r.execute({ query, variables: { owner } }, {}),
      );
    }),
  );

  const owners = TENANTS.map(async (t) => databases[t].select().from(notes));
  expect((await Promise.all(owners)).flat()).toEqual([
    { id: 1, owner: "new red" },
    { id: 1, owner: "new blue" },
  ]);
  expect(lost).toEqual([]);
});

test("a driver gets the runs of equal subscriptions in the storage of each", async () => {
  const { r, databases, as, lost } = await tenants();
  const seen = { red: [] as unknown[], blue: [] as unknown[] };
  const streams = TENANTS.map((tenant) => {
    const query = "subscription { notes { owner } }";
    const events = as(tenant, () => r.subscribe({ query }, {}));
    void as(tenant, async () => {
      for await (const { data } of events) {
        seen[tenant].push(data.notes[0].owner);
      }
    });

    return events;
  });

  await until(() => TENANTS.every((t) => seen[t].length === 1));
  await Promise.all(
    TENANTS.map((t) => databases[t].update(notes).set({ owner: `${t} 2` })),
  );
  r.updated("notes", [1]);
  await until(() => TENANTS.every((t) => seen[t].length === 2));

  expect(seen).toEqual({ red: ["red", "red 2"], blue: ["blue", "blue 2"] });
  expect(lost).toEqual([]);
  await Promise.all(streams.map((events) => events.return()));
});
