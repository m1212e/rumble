// Subscription fields of the app: whose rights their source reads with, and
// events without a value.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { RumbleError, rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const notes = pg.pgTable("notes", {
  id: pg.text().primaryKey(),
  owner: pg.text().notNull(),
  text: pg.text(),
});

/**
 * Ada and Bob have a note each. `caller` is who asks, which a test changes
 * while a subscription runs.
 */
async function setup() {
  const caller = { user: "ada", isRevoked: false };
  const db = await makeDBForTest(
    `create table notes (id text primary key, owner text not null, text text);
     insert into notes values ('1', 'ada'), ('2', 'bob');`,
    defineRelations({ notes }),
  );

  const r = await rumble({
    db,
    context: () => {
      if (caller.isRevoked) {
        throw new RumbleError("Signed out", { code: "FORBIDDEN" });
      }

      return { user: caller.user };
    },
  });

  r.abilities.notes
    .allow(["read", "update", "delete"])
    .when(({ context }) => ({ where: { owner: context.user } }));

  const Note = r.implementObject({ table: "notes" });
  r.implementQuery({ table: "notes" });
  return { db, r, Note, caller };
}

type App = Awaited<ReturnType<typeof setup>>["r"];

/**
 * The results of a subscription over server-sent events, which build the
 * context again.
 */
async function* events(r: App, query: string) {
  const response = await r.handle(
    new Request("http://localhost/graphql", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        accept: "text/event-stream",
      },
      body: JSON.stringify({ query }),
    }),
  );

  const text = response.body!.pipeThrough(new TextDecoderStream());
  for await (const chunk of text as unknown as AsyncIterable<string>) {
    const data = /^event: next\ndata: (.*)$/m.exec(chunk);
    if (data) {
      yield JSON.parse(data[1]!);
    }
  }
}

/**
 * A source that goes on when the test says so.
 */
function steps() {
  const waiting: (() => void)[] = [];
  return {
    next: () => new Promise<void>((resolve) => waiting.push(resolve)),
    go: async () => {
      while (waiting.length === 0) {
        await new Promise((resolve) => setTimeout(resolve, 5));
      }

      waiting.shift()!();
    },
  };
}

type Tools = Parameters<
  Parameters<App["subscriptionField"]>[1]["subscribe"]
>[0];

describe("the source has the rights of the moment", () => {
  const ids = (rows: { id: string }[]) => rows.map(({ id }) => id);
  const all = { where: { id: { isNotNull: true } } } as const;

  const reads: Record<string, (tools: Tools) => Promise<string[]>> = {
    findMany: async ({ guarded }) => ids(await guarded.notes.findMany()),
    findFirst: async ({ guarded }) => [(await guarded.notes.findFirst())!.id],
    count: async ({ guarded }) => {
      const ofAda = await guarded.notes.count({ where: { owner: "ada" } });
      return [ofAda === 1 ? "1" : "2"];
    },
    update: async ({ guarded }) =>
      ids(await guarded.notes.update({ ...all, set: { text: "new" } })),
    "update that counts": async ({ guarded, context }) => {
      const where = { owner: "ada" };
      const set = { text: `by ${context.user}` };
      const updated = await guarded.notes.update({
        where,
        set,
        returning: false,
      });

      return [updated === 1 ? "1" : "2"];
    },
    delete: async ({ guarded }) => ids(await guarded.notes.delete(all)),
    filter: async ({ guarded }) => {
      const where = await guarded.notes.filter("update");
      return ids(await guarded.notes.findMany({ where }));
    },
    sql: async ({ guarded }) => {
      const mine = await guarded.notes.sql("read");
      return ids(await db.select().from(notes).where(mine()));
    },
    transaction: ({ transaction }) =>
      transaction(async ({ guarded }) => ids(await guarded.notes.findMany())),
  };

  let db: Awaited<ReturnType<typeof setup>>["db"];

  test.each(Object.entries(reads))("%s", async (_, read) => {
    const app = await setup();
    db = app.db;
    const source = steps();
    app.r.subscriptionField("ids", {
      type: ["String"],
      subscribe: async function* (tools) {
        yield await read(tools);
        await source.next();
        yield await read(tools);
      },
    });

    const results = events(app.r, "subscription { ids }");
    expect((await results.next()).value).toEqual({ data: { ids: ["1"] } });

    app.caller.user = "bob";
    await source.go();
    expect((await results.next()).value).toEqual({ data: { ids: ["2"] } });
    await results.return();
  });

  test("a caller who lost the context gets no further event", async () => {
    const { r, caller } = await setup();
    const source = steps();
    const started = Promise.withResolvers<void>();
    let isRead = false;
    r.subscriptionField("ids", {
      type: ["String"],
      subscribe: async function* ({ guarded }) {
        started.resolve();
        await source.next();
        const rows = await guarded.notes.findMany();
        isRead = true;
        yield ids(rows);
      },
    });

    const results = events(r, "subscription { ids }");
    const first = results.next();
    await started.promise;
    caller.isRevoked = true;
    await source.go();
    const { errors } = (await first).value;
    expect(errors[0].message).toBe("Signed out");
    expect(isRead).toBe(false);
    expect((await results.next()).done).toBe(true);
  });

  test("a first event that is long in coming is read with them, too", async () => {
    const { r, Note, caller } = await setup();
    const source = steps();
    r.subscriptionField("noteEvent", {
      type: Note,
      nullable: true,
      subscribe: async function* () {
        await source.next();
        yield "1";
      },
    });

    const results = events(r, "subscription { noteEvent { id } }");
    const first = results.next();
    caller.user = "bob";
    await source.go();
    expect((await first).value).toEqual({ data: { noteEvent: null } });
    await results.return();
  });
});

describe("events without a value", () => {
  /**
   * What a client gets of a field with these events.
   */
  async function resultsOf(config: {
    type: (app: Awaited<ReturnType<typeof setup>>) => any;
    nullable?: boolean;
    events: unknown[];
    select?: string;
  }) {
    const app = await setup();
    app.r.subscriptionField("field", {
      type: config.type(app),
      nullable: config.nullable ?? true,
      subscribe: async function* () {
        yield* config.events as any;
      },
    });

    const got: any[] = [];
    const query = `subscription { it: field ${config.select ?? ""} }`;
    for await (const result of events(app.r, query)) {
      got.push(result);
    }

    return got;
  }

  const data = (...values: unknown[]) => values.map((it) => ({ data: { it } }));

  test("a table's object", async () => {
    const type = (app: { Note: unknown }) => app.Note;
    const select = "{ id owner }";
    const note = { id: "1", owner: "ada" };
    expect(
      await resultsOf({ type, select, events: ["1", null, undefined, "1"] }),
    ).toEqual(data(note, null, null, note));

    // rows the caller may not read, or that are gone
    expect(await resultsOf({ type, select, events: ["2", "9", "1"] })).toEqual(
      data(null, null, note),
    );
  });

  test("lists", async () => {
    expect(
      await resultsOf({
        type: ({ Note }) => [Note],
        select: "{ id }",
        events: [null, [], ["1"]],
      }),
    ).toEqual(data(null, [], [{ id: "1" }]));

    expect(
      await resultsOf({ type: () => ["Int"], events: [null, [1]] }),
    ).toEqual(data(null, [1]));
  });

  test("an object type of the app, and scalars", async () => {
    expect(
      await resultsOf({
        type: ({ r }) =>
          r.objectType("Pet", { fields: { name: "String", age: "Int" } }),
        select: "{ name age }",
        events: [null, { name: "Rex", age: 3 }],
      }),
    ).toEqual(data(null, { name: "Rex", age: 3 }));

    expect(await resultsOf({ type: () => "Int", events: [null, 1] })).toEqual(
      data(null, 1),
    );
  });

  test("are errors of fields that can't be null", async () => {
    for (const [type, select] of [
      [({ Note }: any) => Note, "{ id }"],
      [() => "Int", ""],
    ] as const) {
      const results = await resultsOf({
        type,
        select,
        nullable: false,
        events: [null, null],
      });

      expect(results).toHaveLength(1);
      expect(results[0].data).toBeNull();
      expect(results[0].errors).toHaveLength(1);
    }
  });
});
