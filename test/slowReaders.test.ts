// Clients of subscriptions that read slowly, not at all, or leave early, and
// more of them than the engine runs tasks at once.
import { expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { openSocket } from "./openSocket";
import { until } from "./until";

const counters = pg.pgTable("counters", {
  id: pg.integer().primaryKey(),
  value: pg.integer().notNull(),
});

const pause = (ms = 5) => new Promise((resolve) => setTimeout(resolve, ms));

/**
 * An API with a subscription field that makes events as fast as they are taken.
 */
async function setup() {
  const db = await makeDBForTest(
    `create table counters (id integer primary key, value integer not null);
     insert into counters values (1, 0);`,
    defineRelations({ counters }, () => ({})),
  );

  const r = await rumble({ db, subscriptionDebounceMs: 0 });
  r.abilities.counters.allow("read");
  r.implementObject({ table: "counters" });
  r.implementQuery({ table: "counters" });

  const made = { events: 0, ended: false };
  r.subscriptionField("ticks", {
    type: "Int",
    subscribe: async function* () {
      try {
        for (; made.events < 10_000; ) {
          yield ++made.events;
        }
      } finally {
        made.ended = true;
      }
    },
  });

  return { r, db, made };
}

test("the events of `r.subscribe` wait for their reader", async () => {
  const { r, made } = await setup();
  const events = r.subscribe({ query: "subscription { ticks }" }, {});

  await pause();
  expect(made.events).toBeLessThan(5);

  const seen = [];
  for (let i = 0; i < 20; i++) {
    seen.push((await events.next()).value?.data.ticks);
  }

  expect(seen).toEqual(Array.from({ length: 20 }, (_, i) => i + 1));
  expect(made.events).toBeLessThan(25);

  await events.return!();
  await until(() => made.ended);
  expect(await events.next()).toEqual({ value: undefined, done: true });
});

test("reads that wait at the same time get one event each, in order", async () => {
  const { r } = await setup();
  const events = r.subscribe({ query: "subscription { ticks }" }, {});
  const reads = await Promise.all([1, 2, 3].map(() => events.next()));
  expect(reads.map((read) => read.value?.data.ticks)).toEqual([1, 2, 3]);
  await events.return!();
});

test("server-sent events wait for their reader", async () => {
  const { r, made } = await setup();
  const response = await r.handle(
    new Request("http://localhost/graphql", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        accept: "text/event-stream",
      },
      body: JSON.stringify({ query: "subscription { ticks }" }),
    }),
  );

  await pause();
  expect(made.events).toBeLessThan(10);

  const reader = response.body!.getReader();
  let text = "";
  while (!text.includes('"ticks":20}')) {
    text += new TextDecoder().decode((await reader.read()).value);
  }

  expect(text).toContain('"ticks":1}');
  expect(made.events).toBeLessThan(40);

  await reader.cancel();
  await until(() => made.ended);
});

test("a client that leaves before `subscribe` settled ends the source", async () => {
  const { r } = await setup();
  const { promise: opened, resolve: open } = Promise.withResolvers<void>();
  const source = { asked: false, ended: false };

  r.subscriptionField("later", {
    type: "Int",
    subscribe: async () => {
      source.asked = true;
      await opened;

      return {
        [Symbol.asyncIterator]: () => ({
          next: () => new Promise<IteratorResult<number>>(() => {}),
          return: async () => {
            source.ended = true;
            return { value: undefined, done: true as const };
          },
        }),
      };
    },
  });

  const events = r.subscribe({ query: "subscription { later }" }, {});
  await until(() => source.asked);
  await events.return!();
  open();
  await until(() => source.ended);
});

test("a change reaches thousands of subscribers", async () => {
  const { r, db } = await setup();

  // an alias each, so they don't share their runs
  const subscribers = Array.from({ length: 2500 }, (_, i) =>
    r.subscribe(
      { query: `subscription { a${i}: counter(id: 1) { value } }` },
      {},
    ),
  );

  const values = async () => {
    const events = await Promise.all(subscribers.map((s) => s.next()));
    return new Set(events.map(({ value }) => Object.values(value!.data)[0]));
  };

  await values();
  await db.update(counters).set({ value: 1 });
  r.updated("counters", [1]);

  expect([
    ...new Set([...(await values())].map((row: any) => row?.value)),
  ]).toEqual([1]);
  await Promise.all(subscribers.map((s) => s.return!()));
}, 30_000);

/**
 * A socket with a subscription to `ticks`, whose client reads nothing until
 * `read` is called. Each message counts as 100 kB.
 */
async function slowSocket() {
  const { r, made } = await setup();
  const sent: any[] = [];
  const closed: number[] = [];
  let waiting: (() => void) | undefined;
  const peer = {
    bufferedAmount: 0,
    send(text: string) {
      sent.push(JSON.parse(text));
      peer.bufferedAmount += 100_000;
    },
    close: (code: number) => void closed.push(code),
    waitForDrain: () =>
      new Promise<void>((resolve) => {
        waiting = resolve;
      }),
  };

  const read = () => {
    peer.bufferedAmount = 0;
    waiting?.();
  };

  const socket = openSocket(r, peer as any);
  socket.message(JSON.stringify({ type: "connection_init" }));
  await until(() => sent.length === 1);
  const payload = { query: "subscription { ticks }" };
  socket.message(JSON.stringify({ type: "subscribe", id: "1", payload }));
  await until(() => waiting !== undefined);

  return { socket, sent, closed, made, read };
}

test("the events of a WebSocket wait for its client", async () => {
  const { socket, sent, made, read } = await slowSocket();
  await pause(50);
  expect(sent.length).toBeLessThan(15);
  expect(made.events).toBeLessThan(20);

  const before = sent.length;
  read();
  await until(() => sent.length > before + 5);
  const ticks = sent.slice(1).map((message) => message.payload.data.ticks);
  expect(ticks).toEqual(ticks.map((_, i) => i + 1));

  await socket.close();
  await until(() => made.ended);
});

test("a WebSocket whose client sends much and reads nothing is closed", async () => {
  const { socket, closed, made } = await slowSocket();
  const ping = JSON.stringify({
    type: "ping",
    payload: { x: "x".repeat(1_000_000) },
  });

  for (let i = 0; i < 20; i++) {
    socket.message(ping);
  }

  expect(closed).toEqual([1013]);
  await until(() => made.ended);
});
