// A subscription whose field may be null: what awaiting it gives follows every
// change, also those from and to null.

import { afterAll, beforeAll, beforeEach, expect, test } from "bun:test";
import { mkdtemp, rm } from "node:fs/promises";
import { join } from "node:path";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../../lib/ts";
import { makeDBForTest } from "../db/db";
import { serve } from "../serve";
import { until } from "../until";

const drafts = pg.pgTable("drafts", {
  id: pg.text().primaryKey(),
  text: pg.text().notNull(),
});

let r: any;
let db: any;
let server: Awaited<ReturnType<typeof serve>>;
let dir: string;
let generated: any;

/**
 * Has every running `myDraft` read again.
 */
let waiting: (() => void)[] = [];

function sendDrafts() {
  const sources = waiting;
  waiting = [];
  for (const next of sources) {
    next();
  }
}

beforeAll(async () => {
  db = await makeDBForTest(
    "create table drafts (id text primary key, text text not null);",
    defineRelations({ drafts }),
  );

  r = await rumble({ db, subscriptionDebounceMs: 0 });
  r.abilities.drafts.allow("read");
  const Draft = r.implementObject({ table: "drafts" });
  r.implementQuery({ table: "drafts" });
  r.subscriptionField("myDraft", {
    type: Draft,
    nullable: true,
    subscribe: async function* ({ guarded }: any) {
      for (;;) {
        const { promise, resolve } = Promise.withResolvers<void>();
        waiting.push(resolve);
        yield await guarded.drafts.findFirst();
        await promise;
      }
    },
  });

  server = await serve((request) => r.handle(request));

  // inside the package, so the generated code finds its dependencies
  dir = await mkdtemp(join(import.meta.dir, ".generated-"));
  await r.clientCreator({
    outputPath: dir,
    apiUrl: `${server.url}/graphql`,
    rumbleImportPath: join(import.meta.dir, "../../lib/ts/client/index.ts"),
  });

  generated = await import(join(dir, "client.ts"));
});

beforeEach(async () => {
  await db.delete(drafts);
});

afterAll(async () => {
  server.stop();
  await r.close();
  await rm(dir, { recursive: true, force: true });
});

async function write(text: string) {
  await db.insert(drafts).values({ id: "1", text });
  sendDrafts();
}

async function remove() {
  await db.delete(drafts);
  sendDrafts();
}

/**
 * Awaits the draft and stays subscribed to it.
 */
async function open() {
  const request = generated.createClient().subscribe.myDraft({ text: true });
  const seen: (string | undefined)[] = [];
  const stop = request.subscribe((draft: any) => seen.push(draft?.text));
  return { draft: await request, seen, stop };
}

test("a result that is null at first shows what comes later", async () => {
  const { draft, seen, stop } = await open();
  expect(draft.current).toBeNull();

  await write("new");
  await until(() => seen.includes("new"));
  expect(draft.current.text).toBe("new");
  stop();
});

test("a result that becomes null shows null, also to who subscribes then", async () => {
  await write("old");
  const { draft, seen, stop } = await open();
  expect(draft.current.text).toBe("old");

  await remove();
  await until(() => seen.at(-1) === undefined);
  expect(draft.current).toBeNull();

  const later: unknown[] = [];
  const stopLater = draft.subscribe((data: unknown) => later.push(data));
  expect(later).toEqual([null]);

  await write("again");
  await until(() => later.length === 2);
  expect(draft.current.text).toBe("again");
  stopLater();
  stop();
});

test("a result that is never null is the data itself", async () => {
  await write("one");
  const live = await generated
    .createClient()
    .subscribe.drafts({ id: true, text: true });
  expect(live[0].text).toBe("one");
  expect("current" in live).toBe(false);
});
