// What a transaction leaves behind when a write in it is refused, its callback
// throws or its commit fails.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { callers, listener, outcomeOf } from "./guardedWrites";

const accounts = pg.pgTable("accounts", {
  id: pg.integer().primaryKey(),
  owner: pg.text().notNull(),
  balance: pg.integer().notNull(),

  // unique, which the database checks when a transaction ends
  place: pg.integer().notNull(),
});

const audit = pg.pgTable("audit", {
  id: pg.integer().primaryKey(),
  note: pg.text().notNull(),
});

const DDL = `
  create table accounts (id int primary key, owner text not null, balance int not null,
    place int not null unique deferrable initially deferred);
  create table audit (id int primary key, note text not null);
  insert into accounts values (1, 'ada', 10, 1), (2, 'ada', 20, 2), (3, 'bob', 30, 3);
`;

/**
 * Everybody may read all accounts and write their own.
 */
async function setup(pool: { max?: number } = {}) {
  const relations = defineRelations({ accounts, audit }, () => ({}));
  const db = await makeDBForTest(DDL, relations, pool);
  const { pubsub, announced } = listener();
  const r: any = await rumble({ db, pubsub });

  r.abilities.accounts.allow("read");
  r.abilities.accounts
    .allow(["create", "update", "delete"])
    .when(({ context }: any) => ({ where: { owner: context.me } }));

  r.implementObject({ table: "accounts" });
  r.implementQuery({ table: "accounts" });

  const as = callers<{ me: string }>(r);
  return {
    db,
    announced,
    ada: <T>(body: (tools: any) => Promise<T>) => as({ me: "ada" }, body),

    /**
     * The balance and the place of each account.
     */
    stored: async () => {
      const rows = await db.select().from(accounts).orderBy(accounts.id);
      return rows.map(({ balance, place }) => [balance, place]);
    },
  };
}

const START = [
  [10, 1],
  [20, 2],
  [30, 3],
];

const update = (guarded: any, id: number, set: object) =>
  guarded.accounts.updateOne({ where: { id }, set });

const NO_ROW = "No matching `accounts` row to update.";

test("a transaction whose commit fails changes nothing and tells nobody", async () => {
  const { ada, announced, stored } = await setup();
  const move = (first: number, second: number) =>
    outcomeOf(
      ada(({ transaction }) =>
        transaction(async ({ guarded }: any) => {
          await update(guarded, 1, { place: first });
          await update(guarded, 2, { place: second, balance: 21 });
          return "moved";
        }),
      ),
    );

  // both writes work, and the third account has that place already
  expect(await move(2, 3)).toEqual({
    code: undefined,
    message: "Failed query: commit",
  });

  expect(await stored()).toEqual(START);

  // the places are taken only while the transaction runs
  expect(await move(2, 1)).toEqual({ value: "moved" });
  expect(await stored()).toEqual([
    [10, 2],
    [21, 1],
    [30, 3],
  ]);

  expect(announced()).toEqual(['accounts;update;["1","2"]']);
});

test("a write on its own whose commit fails changes nothing and tells nobody", async () => {
  const { ada, announced, stored } = await setup();
  const move = (place: number) =>
    outcomeOf(ada(({ guarded }) => update(guarded, 1, { place })));

  expect(await move(3)).toEqual({
    code: undefined,
    message:
      'duplicate key value violates unique constraint "accounts_place_key"',
  });

  expect(await stored()).toEqual(START);

  expect(await move(4)).toMatchObject({ value: { id: 1, place: 4 } });
  expect(await stored()).toEqual([[10, 4], ...START.slice(1)]);
  expect(announced()).toEqual(['accounts;update;["1"]']);
});

test("a write that still runs when the callback throws is undone too", async () => {
  const { ada, stored } = await setup();
  let last: Promise<unknown> | undefined;

  const outcome = await outcomeOf(
    ada(({ transaction }) =>
      transaction(({ guarded }: any) => {
        const refused = update(guarded, 3, { balance: 0 });
        last = outcomeOf(update(guarded, 1, { balance: 0 }));
        return refused;
      }),
    ),
  );

  await last;
  expect({ outcome, stored: await stored() }).toEqual({
    outcome: { code: "NOT_FOUND", message: NO_ROW },
    stored: START,
  });
});

test("the tools of a finished transaction refuse to write", async () => {
  const { ada, db } = await setup();
  let kept: any;
  await ada(({ transaction }) =>
    transaction(async ({ guarded }: any) => {
      kept = guarded;
      await update(guarded, 1, { balance: 11 });
    }),
  );

  const outcome = await db.transaction(async (tx) => {
    await tx.select().from(audit);
    return outcomeOf(update(kept, 1, { balance: 12 }));
  });

  expect(outcome).toEqual({
    code: undefined,
    message: expect.stringContaining("the transaction is over"),
  });
});

test("a refused write leaves the caller's own statement beside it alone", async () => {
  const { ada, db } = await setup();
  const results = await ada(({ transaction }) =>
    transaction(({ guarded, tx }: any) =>
      Promise.allSettled([
        update(guarded, 3, { balance: 0 }),
        tx.insert(audit).values({ id: 1, note: "tried" }),
      ]),
    ),
  );

  const statuses = (results as any[]).map((result) => result.status);
  expect({ statuses, audit: await db.select().from(audit) }).toEqual({
    statuses: ["rejected", "fulfilled"],
    audit: [{ id: 1, note: "tried" }],
  });
});

/**
 * Reads the first account again and again while `write` runs in the same
 * transaction. Returns how the write ended and what the reads saw.
 */
async function readDuring(ada: any, write: (guarded: any) => Promise<unknown>) {
  return ada(({ transaction }: any) =>
    transaction(async ({ guarded }: any) => {
      let running = true;
      const written = outcomeOf(write(guarded)).finally(() => {
        running = false;
      });

      const owners = new Set<string>();
      while (running) {
        const account = await guarded.accounts.findFirst({ where: { id: 1 } });
        owners.add(account.owner);
      }

      return { written: await written, owners: [...owners] };
    }),
  );
}

test("reads go on while the database refuses a write in the same transaction", async () => {
  const { ada } = await setup();
  const row = { id: 1, owner: "ada", balance: 1, place: 9 };

  expect(
    await readDuring(ada, (guarded) => guarded.accounts.insert(row)),
  ).toEqual({
    written: {
      code: undefined,
      message: 'duplicate key value violates unique constraint "accounts_pkey"',
    },
    owners: ["ada"],
  });
});

test("reads in the same transaction never see what a refused write takes back", async () => {
  const { ada } = await setup();
  const give = (guarded: any) => update(guarded, 1, { owner: "bob" });

  expect(await readDuring(ada, give)).toEqual({
    written: {
      code: "FORBIDDEN",
      message: "Not allowed to update this `accounts` like that",
    },
    owners: ["ada"],
  });
});

describe("a nested transaction", () => {
  test("undoes writes that still run when its callback throws", async () => {
    const { ada, stored } = await setup();
    const late: Promise<unknown>[] = [];
    await ada(({ transaction }) =>
      transaction(async ({ guarded, transaction }: any) => {
        await update(guarded, 1, { balance: 11 });
        const outcome = await outcomeOf(
          transaction(async ({ guarded }: any) => {
            for (const balance of [12, 13, 14]) {
              late.push(outcomeOf(update(guarded, 2, { balance })));
            }

            throw new Error("changed my mind");
          }),
        );

        expect(outcome).toMatchObject({ message: "changed my mind" });
      }),
    );

    // they ran in the nested one, not after it
    expect(await Promise.all(late)).toMatchObject([
      { value: { balance: 12 } },
      { value: { balance: 13 } },
      { value: { balance: 14 } },
    ]);
    expect(await stored()).toEqual([[11, 1], ...START.slice(1)]);
  });

  test("takes no more writes when it is over, and the outer one does", async () => {
    const { ada, stored } = await setup();
    const outcome = await ada(({ transaction }) =>
      transaction(async (outer: any) => {
        let kept: any;
        const answer = await outer.transaction(async ({ guarded }: any) => {
          kept = guarded;
          return update(guarded, 1, { balance: 11 });
        });

        const refused = await outcomeOf(update(kept, 1, { balance: 12 }));
        await update(outer.guarded, 2, { balance: 21 });
        return { answer, refused };
      }),
    );

    expect(outcome).toMatchObject({
      answer: { id: 1, balance: 11 },
      refused: { message: "rumble: the transaction is over" },
    });
    expect(await stored()).toEqual([[11, 1], [21, 2], START[2]!]);
  });
});

test("writes of a failed transaction stay out of the next one on its connection", async () => {
  const { ada, db, stored } = await setup({ max: 2 });
  const late: Promise<unknown>[] = [];
  const failed = outcomeOf(
    ada(({ transaction }) =>
      transaction(async ({ guarded }: any) => {
        for (const balance of [11, 12, 13, 14]) {
          late.push(outcomeOf(update(guarded, 1, { balance })));
        }

        throw new Error("changed my mind");
      }),
    ),
  );

  // as many as there are connections, so one gets that of the failed one
  const others = [1, 2, 3].map((id) =>
    db.transaction(async (tx) => {
      await tx.insert(audit).values({ id, note: "beside it" });
      await Bun.sleep(30);
    }),
  );

  await Promise.all([failed, ...others]);
  await Promise.all(late);
  expect(await stored()).toEqual(START);
  expect(await db.$count(audit)).toBe(3);
});

test("a transaction hands back its connections, whether it commits or not", async () => {
  const { ada, stored } = await setup({ max: 2 });
  for (let balance = 0; balance < 25; balance++) {
    await outcomeOf(
      ada(({ transaction }) =>
        transaction(async ({ guarded }: any) => {
          await update(guarded, 1, { balance });
          if (balance % 2) {
            throw new Error("undo this one");
          }
        }),
      ),
    );
  }

  expect(await stored()).toEqual([[24, 1], ...START.slice(1)]);
});
