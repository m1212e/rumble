// What a resolver may do inside the callback of its `transaction`, besides
// what the callback gets.
import { describe, expect, test } from "bun:test";
import { defineRelations, eq } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { until } from "./until";

const jobs = pg.pgTable("jobs", {
  id: pg.integer().primaryKey(),
  note: pg.text(),
});

async function setup() {
  const db = await makeDBForTest(
    "create table jobs (id int primary key, note text); insert into jobs values (1, 'a'), (2, 'a');",
    defineRelations({ jobs }, () => ({})),
  );

  const r: any = await rumble({ db });
  r.abilities.jobs.allow(["read", "create", "update", "delete"]);
  r.implementObject({ table: "jobs" });
  r.implementQuery({ table: "jobs" });

  let body: (tools: any) => Promise<unknown>;
  r.mutationField("run", {
    type: "JSON",
    resolve: async (tools: any) => (await body(tools)) ?? null,
  });

  /**
   * What `run` answers, or the message of its error.
   */
  const inResolver = async (callback: typeof body) => {
    body = callback;
    const { data, errors } = await r.execute({ query: "mutation { run }" }, {});
    return errors ? errors[0].message : data.run;
  };

  const notes = async () =>
    (await db.select().from(jobs).orderBy(jobs.id)).map((job) => job.note);

  return { db, r, inResolver, notes };
}

describe("the resolver's own tools in its transaction", async () => {
  const { db, r, inResolver, notes } = await setup();
  const where = { id: 1 };
  const set = { note: "b" };

  // each would wait for a connection, or for a row the transaction locks
  test.each<[string, (tools: any) => Promise<unknown>]>([
    ["insert", ({ guarded }) => guarded.jobs.insert({ id: 3 })],
    ["update", ({ guarded }) => guarded.jobs.update({ where, set })],
    ["updateOne", ({ guarded }) => guarded.jobs.updateOne({ where, set })],
    [
      "updateOrThrow",
      ({ guarded }) => guarded.jobs.updateOrThrow({ where, set }),
    ],
    ["delete", ({ guarded }) => guarded.jobs.delete({ where })],
    ["deleteOne", ({ guarded }) => guarded.jobs.deleteOne({ where })],
    ["deleteOrThrow", ({ guarded }) => guarded.jobs.deleteOrThrow({ where })],
    ["transaction", ({ transaction }) => transaction(async () => 1)],
  ])("%s is refused, and the transaction undone", async (_, write) => {
    const answer = await inResolver((outer) =>
      outer.transaction(async ({ tx }: any) => {
        await tx.update(jobs).set({ note: "locked" });
        await write(outer);
      }),
    );

    expect(answer).toContain("can't run inside of its `transaction`");
    expect(await notes()).toEqual(["a", "a"]);
  });

  test("reads see what is committed", async () => {
    const answer = await inResolver((outer) =>
      outer.transaction(async ({ tx }: any) => {
        await tx.update(jobs).set({ note: "b" }).where(eq(jobs.id, 1));
        const job = await outer.guarded.jobs.findFirst({ where });
        await tx.update(jobs).set({ note: "a" }).where(eq(jobs.id, 1));
        return job.note;
      }),
    );

    expect(answer).toBe("a");
  });

  test("writes are fine before and after it", async () => {
    const answer = await inResolver(async ({ guarded, transaction }) => {
      const insert = () => guarded.jobs.insert({ id: 9, note: "c" });
      await insert();
      await transaction(async (tools: any) =>
        tools.guarded.jobs.delete({ where: { id: 9 } }),
      );
      await insert();
      const [gone] = await guarded.jobs.delete({ where: { id: 9 } });
      return gone.note;
    });

    expect(answer).toBe("c");
  });

  test("another request may write", async () => {
    const other = await setup();
    const answer = await inResolver(({ transaction }) =>
      transaction(() =>
        other.inResolver(({ guarded }) =>
          guarded.jobs.updateOne({ where, set }).then((job: any) => job.note),
        ),
      ),
    );

    expect(answer).toBe("b");
  });

  test.each<[string, (tools: any, body: any) => Promise<unknown>]>([
    ["it", (_, body) => body()],
    ["one inside of it", ({ transaction }, body) => transaction(body)],
  ])(
    "a change announced in %s reaches subscribers once it is committed",
    async (_, nest) => {
      const seen: string[][] = [];
      const live = r.subscribe({ query: "subscription { jobs { id } }" }, {});
      (async () => {
        for await (const { data } of live) {
          seen.push(data.jobs.map((job: any) => job.id));
        }
      })();

      await until(() => seen.length > 0);
      await inResolver(({ transaction }) =>
        transaction(async (tools: any) => {
          await tools.tx.insert(jobs).values({ id: 5 });
          await nest(tools, async () => r.inserted("jobs", [5]));
          // a subscription reads before the commit
          await Bun.sleep(300);
        }),
      );

      await until(() => seen.at(-1)!.includes("5"));
      await live.return();
      await db.delete(jobs).where(eq(jobs.id, 5));
    },
  );
});
