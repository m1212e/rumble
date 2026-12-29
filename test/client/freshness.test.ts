// What the generated client hands out over time: the current data on every
// await, what every subscriber gets, and what happens after a failure. A real
// server answers, so urql's cache and transport take part.

import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdtemp, rm } from "node:fs/promises";
import { join } from "node:path";
import { defineRelations, eq } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../../lib/ts";
import { makeDBForTest } from "../db/db";
import { serve } from "../serve";

process.env.NODE_ENV ??= "development";

const notes = pg.pgTable("notes", {
  id: pg.text().primaryKey(),
  title: pg.text().notNull(),
  comment: pg.text(),
  rank: pg.integer(),
});

const seats = pg.pgTable(
  "seats",
  { room: pg.text(), id: pg.text(), guest: pg.text() },
  (t) => [pg.primaryKey({ columns: [t.room, t.id] })],
);

let db: any;
let r: any;
let server: Awaited<ReturnType<typeof serve>>;
let dir: string;

/**
 * A client generated anew, so its cache is empty.
 */
async function freshClient(options = {}) {
  const outputPath = await mkdtemp(join(dir, "client-"));
  await r.clientCreator({
    outputPath,
    apiUrl: `${server.url}/graphql`,
    rumbleImportPath: join(import.meta.dir, "../../lib/ts/client/index.ts"),
    ...options,
  });

  return (await import(join(outputPath, "client.ts"))).createClient();
}

/**
 * Ends the streamed responses that run, as a server that goes away does.
 */
let breakStreams: ((how: "cut" | "close") => void)[] = [];

/**
 * What the server answers instead of the API, while it is away.
 */
let away: Response | undefined;

function breakable(response: Response): Response {
  if (away) {
    return away.clone();
  }

  if (!response.headers.get("content-type")?.includes("event-stream")) {
    return response;
  }

  const reader = response.body!.getReader();
  const body = new ReadableStream({
    start(controller) {
      breakStreams.push((how) => {
        if (how === "cut") {
          controller.error(new Error("cut"));
        } else {
          controller.close();
        }

        reader.cancel();
      });
    },
    async pull(controller) {
      const { done, value } = await reader.read();
      try {
        if (done) {
          controller.close();
        } else {
          controller.enqueue(value);
        }
      } catch {
        // broken meanwhile
      }
    },
    cancel: () => reader.cancel(),
  });

  return new Response(body, response);
}

/**
 * Waits until `check` holds, for 3 seconds at most.
 */
async function until(check: () => boolean) {
  const deadline = Date.now() + 3000;
  while (!check()) {
    if (Date.now() > deadline) {
      throw new Error(`not in time: ${check}`);
    }

    await new Promise((done) => setTimeout(done, 5));
  }
}

const settled = (promise: Promise<unknown>, ms = 3000) =>
  Promise.race([
    promise,
    new Promise((done) => setTimeout(done, ms, "never settled")),
  ]);

beforeAll(async () => {
  db = await makeDBForTest(
    `create table notes (id text primary key, title text not null, comment text, rank integer);
     create table seats (room text, id text, guest text, primary key (room, id));
     insert into notes values ('a', 'first', 'well', 1), ('b', 'second', null, 2), ('c', 'first', null, 3);
     insert into seats values ('red', '1', 'Ada'), ('blue', '1', 'Bob');`,
    defineRelations({ notes, seats }, () => ({})),
  );

  r = await rumble({ db, subscriptionDebounceMs: 0 });
  for (const table of ["notes", "seats"]) {
    r.abilities[table].allow(["read", "update", "create", "delete"]);
    r.implementObject({ table });
    r.implementQuery({ table });
  }

  r.subscriptionField("silence", {
    type: "Int",
    subscribe: async function* ({ signal }: any) {
      await new Promise((done) => signal.addEventListener("abort", done));
    },
  });

  r.subscriptionField("nothing", {
    type: "Int",
    subscribe: async function* () {},
  });

  server = await serve(async (request) => breakable(await r.handle(request)));
  // inside the package, so the generated code finds its dependencies
  dir = await mkdtemp(join(import.meta.dir, ".generated-"));
});

afterAll(async () => {
  server.stop();
  await r.close();
  await rm(dir, { recursive: true, force: true });
});

const titleOf = (id: string) => ({ __args: { id }, id: true, title: true });

describe("awaiting a query", () => {
  test("gives the current data, not what an earlier one left in the cache", async () => {
    const client = await freshClient();
    expect((await client.query.note(titleOf("b"))).title).toBe("second");

    await db.update(notes).set({ title: "new" }).where(eq(notes.id, "b"));
    expect((await client.query.note(titleOf("b"))).title).toBe("new");
  });

  test("gives no null for a field that the cache lacks", async () => {
    const client = await freshClient();
    await client.query.note(titleOf("a"));

    const selection = { ...titleOf("a"), comment: true };
    expect((await client.query.note(selection)).comment).toBe("well");

    // neither does a subscriber see one
    const other = await freshClient();
    await other.query.note(titleOf("a"));
    const seen: unknown[] = [];
    const stop = other.query
      .note(selection)
      .subscribe((note: any) => seen.push(note?.comment));

    await until(() => seen.length > 0);
    stop();
    expect(seen).toEqual(["well"]);
  });

  test("a subscriber gets the cached data first, then the current one", async () => {
    const client = await freshClient();
    await client.query.note(titleOf("c"));
    await db.update(notes).set({ title: "changed" }).where(eq(notes.id, "c"));

    const seen: string[] = [];
    const stop = client.query
      .note(titleOf("c"))
      .subscribe((note: any) => seen.push(note.title));

    await until(() => seen.includes("changed"));
    stop();
    expect(seen).toEqual(["first", "changed"]);
  });

  test("rows of a key of several columns stay apart in the cache", async () => {
    const client = await freshClient();
    const seats = await client.query.seats({
      __args: { orderBy: { room: "asc" } },
      room: true,
      id: true,
      guest: true,
    });

    expect(seats.map((seat: any) => seat.guest)).toEqual(["Bob", "Ada"]);
  });
});

describe("sorting by several keys", () => {
  test("follows their order, also when the same keys come the other way round", async () => {
    await db.delete(notes);
    await db.insert(notes).values([
      { id: "1", title: "b", rank: 1 },
      { id: "2", title: "a", rank: 2 },
      { id: "3", title: "a", rank: 1 },
    ]);

    const client = await freshClient();
    const ids = async (orderBy: object) =>
      (await client.query.notes({ __args: { orderBy }, id: true }))
        .map((note: any) => note.id)
        .join();

    expect(await ids({ title: "asc", rank: "asc" })).toBe("3,2,1");
    expect(await ids({ rank: "asc", title: "asc" })).toBe("3,1,2");
    expect(await ids({ rank: "asc", THEN: { title: "desc" } })).toBe("1,3,2");
    expect(await ids({})).toHaveLength(5);
  });
});

describe("equal subscriptions", () => {
  test("each gets the first result and every change; the last one ends it", async () => {
    await db.delete(notes);
    await db.insert(notes).values({ id: "s", title: "one" });

    const client = await freshClient();
    const stops: (() => void)[] = [];
    const seen: string[][] = [[], []];
    for (const list of seen) {
      const live: any = await settled(client.subscribe.note(titleOf("s")));
      expect(live.title).toBe("one");
      stops.push(live.subscribe((note: any) => list.push(note.title)));
    }

    expect(r.activeSubscriptions()).toBe(1);

    await db.update(notes).set({ title: "two" });
    r.updated("notes", ["s"]);
    await until(() => seen.every((list) => list.includes("two")));
    expect(seen).toEqual([
      ["one", "two"],
      ["one", "two"],
    ]);

    stops[0]!();
    await db.update(notes).set({ title: "three" });
    r.updated("notes", ["s"]);
    await until(() => seen[1]!.includes("three"));
    expect(seen[0]).toEqual(["one", "two"]);

    stops[1]!();
    await until(() => r.activeSubscriptions() === 0);
  });

  test("a later one starts with the latest result", async () => {
    await db.delete(notes);
    await db.insert(notes).values({ id: "l", title: "old" });

    const client = await freshClient();
    const live = await client.subscribe.note(titleOf("l"));
    const seen: string[] = [];
    const stop = live.subscribe((note: any) => seen.push(note.title));

    await db.update(notes).set({ title: "latest" });
    r.updated("notes", ["l"]);
    await until(() => seen.includes("latest"));

    const later: any = await settled(client.subscribe.note(titleOf("l")));
    expect(later.title).toBe("latest");
    stop();
    await until(() => r.activeSubscriptions() === 0);
  });
});

describe("stopping", () => {
  test("before the first event ends the subscription", async () => {
    const client = await freshClient();
    const stop = client.subscribe.silence().subscribe(() => {});
    await until(() => r.activeSubscriptions() === 1);
    stop();
    await until(() => r.activeSubscriptions() === 0);
  });

  test("keeps the request of someone who awaits the result", async () => {
    const client = await freshClient();
    await db.delete(notes);
    await db.insert(notes).values({ id: "w", title: "waited for" });

    const request = client.query.note(titleOf("w"));
    const result = request.then((note: any) => note.title);
    request.subscribe(() => {})();
    expect(await settled(result)).toBe("waited for");

    // awaited only after the last subscriber left: it asks again
    const late = client.subscribe.note(titleOf("w"));
    late.subscribe(() => {})();
    expect(((await settled(late)) as any).title).toBe("waited for");
    await until(() => r.activeSubscriptions() === 0);
  });

  test("a subscription that ends without an event rejects", async () => {
    const client = await freshClient();
    await expect(settled(client.subscribe.nothing())).rejects.toThrow();
  });
});

describe("with forceReactivity", () => {
  test("the awaited store starts with the first result", async () => {
    await db.delete(notes);
    await db.insert(notes).values({ id: "f", title: "forced" });
    const client = await freshClient({ forceReactivity: true });

    for (const verb of ["query", "subscribe"]) {
      const store: any = await settled(client[verb].note(titleOf("f")));
      const seen: string[] = [];
      const stop = store.subscribe((note: any) => seen.push(note.title));
      expect(seen).toEqual(["forced"]);
      stop();
    }

    await until(() => r.activeSubscriptions() === 0);
  });
});

describe("after a failure", () => {
  test("a subscription goes on with the next result", async () => {
    await db.delete(notes);
    await db.insert(notes).values({ id: "e", title: "here" });

    const client = await freshClient();
    const live = await client.subscribe.note(titleOf("e"));
    const seen: string[] = [];
    const stop = live.subscribe((note: any) => seen.push(note.title));

    await db.delete(notes);
    r.deleted("notes", ["e"]);
    await new Promise((done) => setTimeout(done, 100));

    for (const title of ["back", "again"]) {
      await db
        .insert(notes)
        .values({ id: "e", title })
        .onConflictDoUpdate({ target: notes.id, set: { title } });
      r.updated("notes", ["e"]);
      await until(() => seen.includes(title));
    }

    expect(seen).toEqual(["here", "back", "again"]);
    stop();
    await until(() => r.activeSubscriptions() === 0);
  });

  describe("a subscription comes back with the current data", () => {
    const change = async (title: string) => {
      await db.update(notes).set({ title });
      r.updated("notes", ["r"]);
    };

    const follow = async () => {
      await db.delete(notes);
      await db.insert(notes).values({ id: "r", title: "before" });
      breakStreams = [];

      const client = await freshClient();
      const seen: string[] = [];
      const live = client.subscribe.note(titleOf("r"));
      const stop = live.subscribe((note: any) => seen.push(note.title));
      await until(() => seen.includes("before"));
      return { seen, stop };
    };

    const goesOn = async ({
      seen,
      stop,
    }: Awaited<ReturnType<typeof follow>>) => {
      await until(() => seen.includes("meanwhile"));
      await change("after");
      await until(() => seen.includes("after"));
      expect(seen).toEqual(["before", "meanwhile", "after"]);

      stop();
      await until(() => r.activeSubscriptions() === 0);
    };

    test.each(["cut", "close"] as const)(
      "after its connection was lost (%s)",
      async (how) => {
        const live = await follow();
        for (const end of breakStreams) {
          end(how);
        }

        await until(() => r.activeSubscriptions() === 0);
        await change("meanwhile");
        await goesOn(live);
      },
    );

    test("after a proxy answered for a server that restarts", async () => {
      const live = await follow();
      away = new Response("<html>Bad Gateway</html>", {
        status: 502,
        headers: { "content-type": "text/html" },
      });

      try {
        for (const end of breakStreams) {
          end("cut");
        }

        await change("meanwhile");
        // as long as the first attempt may take
        await new Promise((done) => setTimeout(done, 1100));
      } finally {
        away = undefined;
      }

      await goesOn(live);
    });

    test("after the database failed", async () => {
      const live = await follow();
      await db.execute("alter table notes rename to notes_away");
      r.updated("notes", ["r"]);
      await until(() => r.activeSubscriptions() === 0);
      await db.execute("alter table notes_away rename to notes");
      await change("meanwhile");
      await goesOn(live);
    });
  });

  test("a failed first load rejects who awaits it, and leaves who only subscribed alone", async () => {
    const client = await freshClient();
    await expect(client.query.note(titleOf("lost"))).rejects.toThrow(
      "note not found",
    );

    const unhandled: unknown[] = [];
    const listen = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", listen);

    try {
      const seen: unknown[] = [];
      const stop = client.query
        .note(titleOf("lost"))
        .subscribe((note: any) => seen.push(note));

      await new Promise((done) => setTimeout(done, 200));
      stop();
      expect(seen).toEqual([]);
      expect(unhandled).toEqual([]);
    } finally {
      process.off("unhandledRejection", listen);
    }
  });
});
