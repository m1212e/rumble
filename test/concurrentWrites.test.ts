// Guarded writes that meet: several callers at one row, transactions at the
// same rows, and one mutation that a document selects twice.
import { expect, test } from "bun:test";
import { defineRelations, inArray, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { callers, listener, outcomeOf } from "./guardedWrites";
import { isolated } from "./isolated";
import { random, SEED } from "./random";
import { until } from "./until";

const jobs = pg.pgTable("jobs", {
  id: pg.integer().primaryKey(),
  owner: pg.text().notNull(),
  worker: pg.text(),
  note: pg.text(),
});

const accounts = pg.pgTable("accounts", {
  id: pg.integer().primaryKey(),
  balance: pg.integer().notNull(),
});

const tasks = pg.pgTable("tasks", {
  id: pg.integer().primaryKey(),
  job: pg.integer().notNull(),
});

const DDL = `
  create table jobs (id int primary key, owner text not null, worker text, note text);
  create table accounts (id int primary key, balance int not null);
  create table tasks (id int primary key, job int not null references jobs);
  insert into jobs values (1, 'ada');
  insert into accounts select id, 100 from generate_series(1, 5) as id;
`;

/**
 * Everybody may read all jobs, and change their own.
 */
async function setup() {
  const relations = defineRelations({ jobs, accounts, tasks }, () => ({}));
  const db = await makeDBForTest(DDL, relations);
  const { pubsub, announced } = listener();
  const r: any = await rumble({ db, pubsub });

  r.abilities.jobs.allow(["create", "read"]);
  r.abilities.jobs
    .allow(["update", "delete"])
    .when(({ context }: any) => ({ where: { owner: context.me } }));

  r.abilities.tasks.allow(["create", "read"]);
  r.abilities.accounts.allow(["read", "update"]);
  for (const table of ["jobs", "accounts", "tasks"]) {
    r.implementObject({ table });
    r.implementQuery({ table });
  }

  const as = callers<{ me: string }>(r);
  return {
    r,
    db,
    announced,
    ada: <T>(body: (tools: any) => Promise<T>) => as({ me: "ada" }, body),
    job: async (): Promise<unknown> => (await db.select().from(jobs))[0],
    balances: async () => {
      const rows = await db.select().from(accounts).orderBy(accounts.id);
      return rows.map(({ balance }) => balance);
    },
  };
}

type Setup = Awaited<ReturnType<typeof setup>>;

/**
 * Starts `calls` while another transaction has made `change`, and commits it
 * once all of them wait for its lock. Returns what the calls came to.
 */
async function whileLocked(
  { db }: Setup,
  change: object,
  calls: (() => Promise<any>)[],
) {
  let outcomes: Promise<any>[] = [];
  await db.transaction(async (tx) => {
    await tx.update(jobs).set(change);
    outcomes = calls.map((call) => outcomeOf(call()));

    const deadline = performance.now() + 5000;
    while ((await waiting(db)) < calls.length) {
      if (performance.now() > deadline) {
        throw new Error(`not all of ${calls.length} calls wait for the lock`);
      }
    }
  });

  return Promise.all(outcomes);
}

/**
 * How many sessions wait for a lock.
 */
async function waiting(db: Setup["db"]) {
  const { rows } = await db.execute<{ count: number }>(sql`
    select count(*)::int as count from pg_stat_activity
    where wait_event_type = 'Lock' and datname = current_database()
  `);

  return rows[0]!.count;
}

const NOT_FOUND = { code: "NOT_FOUND" };

test("one of two callers who claim a row at the same time gets it", async () => {
  const given = await setup();
  const claim = (worker: string) => () =>
    given.ada(({ guarded }) =>
      guarded.jobs.updateOne({
        where: { id: 1, worker: { isNull: true } },
        set: { worker },
      }),
    );

  const outcomes = await whileLocked(given, { note: "locked" }, [
    claim("first"),
    claim("second"),
  ]);

  const winner = outcomes.find(({ value }) => value)?.value.worker;
  expect(outcomes.filter(({ value }) => !value)).toMatchObject([NOT_FOUND]);
  expect(await given.job()).toMatchObject({ worker: winner });
});

test("one of two callers who delete a row at the same time gets it", async () => {
  const given = await setup();
  const remove = () =>
    given.ada(({ guarded }) => guarded.jobs.deleteOne({ where: { id: 1 } }));

  const outcomes = await whileLocked(given, { note: "locked" }, [
    remove,
    remove,
  ]);

  expect(outcomes.filter(({ value }) => !value)).toMatchObject([NOT_FOUND]);
  expect(given.announced()).toEqual(['jobs;delete;["1"]']);
});

const where = { id: 1 };

// what the rule for updates asks for
const set = { owner: "ada", note: "mine" };

const WRITES: Record<string, (guarded: any) => Promise<unknown>> = {
  update: ({ jobs }) => jobs.update({ where, set }),
  updateOne: ({ jobs }) => jobs.updateOne({ where, set }),
  delete: ({ jobs }) => jobs.delete({ where }),
  deleteOne: ({ jobs }) => jobs.deleteOne({ where }),
};

test.each(Object.keys(WRITES))(
  "%s leaves a row alone that got another owner while it waited",
  async (call) => {
    const given = await setup();
    const write = () => given.ada(({ guarded }) => WRITES[call]!(guarded));

    await whileLocked(given, { owner: "bob" }, [write]);
    expect(await given.job()).toEqual({
      id: 1,
      owner: "bob",
      worker: null,
      note: null,
    });

    // the same write works while the row is ada's
    await given.db.update(jobs).set({ owner: "ada" });
    await write();
    expect(await given.job()).toEqual(
      call.startsWith("delete")
        ? undefined
        : { id: 1, owner: "ada", worker: null, note: "mine" },
    );
  },
);

test("deleteOne throws when the row got another owner while it waited", async () => {
  const given = await setup();
  const [outcome] = await whileLocked(given, { owner: "bob" }, [
    () => given.ada(({ guarded }) => WRITES.deleteOne!(guarded)),
  ]);

  expect({ outcome, announced: given.announced() }).toMatchObject({
    outcome: NOT_FOUND,
    announced: [],
  });
});

test("transfers at the same time move each amount once, or not at all", async () => {
  const { ada, balances } = await setup();
  const r = random();
  const transfers = Array.from({ length: 60 }, () => {
    const from = r.int(1, 5);
    return {
      from,
      to: ((from + r.int(0, 3)) % 5) + 1,
      amount: r.int(1, 30),
      fails: r.chance(0.3),
    };
  });

  const outcomes = await Promise.all(
    transfers.map(({ from, to, amount, fails }) =>
      outcomeOf(
        ada(({ transaction }) =>
          transaction(async ({ guarded, tx }: any) => {
            const [a, b] = await tx
              .select()
              .from(accounts)
              .where(inArray(accounts.id, [from, to]))
              .orderBy(accounts.id)
              .for("update");

            const change = a.id === from ? amount : -amount;
            await Promise.all([
              guarded.accounts.updateOne({
                where: { id: a.id },
                set: { balance: a.balance - change },
              }),
              guarded.accounts.updateOne({
                where: { id: b.id },
                set: { balance: b.balance + change },
              }),
            ]);

            if (fails) {
              throw new Error("undo");
            }

            return "moved";
          }),
        ),
      ),
    ),
  );

  expect(outcomes).toEqual(
    transfers.map(({ fails }) =>
      fails ? { code: undefined, message: "undo" } : { value: "moved" },
    ),
  );

  const expected = Array(5).fill(100);
  for (const { from, to, amount, fails } of transfers) {
    expected[from - 1] -= fails ? 0 : amount;
    expected[to - 1] += fails ? 0 : amount;
  }

  expect({ seed: SEED, balances: await balances() }).toEqual({
    seed: SEED,
    balances: expected,
  });
});

test("of two transactions that wait for each other one fails as a whole", async () => {
  const { ada, balances } = await setup();
  const started = [
    Promise.withResolvers<void>(),
    Promise.withResolvers<void>(),
  ];

  /**
   * Sets both accounts to `balance`, the second one once both transactions
   * have set their first.
   */
  const both = (balance: number, ids: number[], turn: number) =>
    outcomeOf(
      ada(({ transaction }) =>
        transaction(async ({ guarded }: any) => {
          for (const id of ids) {
            await guarded.accounts.updateOne({
              where: { id },
              set: { balance },
            });
            started[turn]!.resolve();
            await Promise.all(started.map(({ promise }) => promise));
          }

          return balance;
        }),
      ),
    );

  const outcomes: any[] = await Promise.all([
    both(1, [1, 2], 0),
    both(2, [2, 1], 1),
  ]);

  const kept = outcomes.find(({ value }) => value)?.value;
  expect(outcomes).toContainEqual({
    code: undefined,
    message: "deadlock detected",
  });

  expect(await balances()).toEqual([kept, kept, 100, 100, 100]);
});

test("two callers can both add a row and then update the one it points at", async () => {
  const { ada, job } = await setup();
  const added: number[] = [];

  const add = (id: number) =>
    ada(({ transaction }) =>
      transaction(async ({ guarded }: any) => {
        await guarded.tasks.insert({ id, job: 1 });
        added.push(id);
        await until(() => added.length === 2);
        return guarded.jobs.updateOne({
          where: { id: 1 },
          set: { note: "busy" },
        });
      }),
    );

  await Promise.all([add(1), add(2)]);
  expect(await job()).toMatchObject({ note: "busy" });
});

test("a write finishes on a full pool when a filter or a rule asks the database", async () => {
  const works = {
    read: { id: 1, note: "old" },
    written: [1, 2, 3, 4].map((id) => ({ id, note: "new" })),
    inTransaction: { id: 5, note: "new" },
  };

  expect(await isolated("checksInDatabase")).toEqual({
    filter: works,
    rule: works,
  });
});

test("a mutation field that two fragments select runs once", async () => {
  const { r, balances } = await setup();
  r.mutationField("deposit", {
    type: "Int",
    resolve: async ({ guarded }: any) => {
      const { balance } = await guarded.accounts.findFirst({ where });
      const set = { balance: balance + 1 };
      return (await guarded.accounts.updateOne({ where, set })).balance;
    },
  });

  const query = `
    mutation { ...A ...B }
    fragment A on Mutation { deposit }
    fragment B on Mutation { deposit }
  `;

  const result = await r.execute({ query }, {});
  expect({ result, balances: await balances() }).toEqual({
    result: { data: { deposit: 101 } },
    balances: [101, 100, 100, 100, 100],
  });
});
