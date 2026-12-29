// The pubsub adapters (Postgres LISTEN/NOTIFY, Redis), the batching of
// outgoing change announcements, and how an instance treats the messages a
// pubsub delivers.
import { afterAll, describe, expect, test } from "bun:test";
import { eq } from "drizzle-orm";
import { Pool } from "pg";
import { type PubSub, postgresPubSub, redisPubSub, rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";

const url =
  process.env.DATABASE_URL ??
  "postgresql://postgres:postgres@localhost:5432/postgres";

/**
 * Resolves once `check` holds, failing after `ms`.
 */
async function until(check: () => boolean, ms = 3000) {
  const deadline = Date.now() + ms;
  while (!check()) {
    if (Date.now() > deadline) {
      throw new Error("condition not met in time");
    }

    await new Promise((r) => setTimeout(r, 5));
  }
}

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((res) => {
    resolve = res;
  });

  return { promise, resolve };
}

describe("publishing changes", () => {
  /**
   * An instance publishing with `publish`; messages without its id.
   */
  async function publisher(publish: (message: string) => void | Promise<void>) {
    const errors: string[] = [];
    const { db } = await makeSeededDBInstanceForTest();
    const r = await rumble({
      db,
      pubsub: {
        publish: (m) => publish(m.slice(m.indexOf(":") + 1)),
        subscribe: () => {},
      },
      onError: (m) => errors.push(m),
    });

    r.abilities.users.allow("read");
    r.implementObject({ table: "users" });
    r.implementQuery({ table: "users" });
    return { r, errors };
  }

  const idle = () => new Promise((r) => setTimeout(r, 50));

  test("the changes of one tick go out as one packed message, merged per model", async () => {
    const sent: string[] = [];
    const { r } = await publisher((m) => void sent.push(m));
    r.updated("users", ["a"]);
    r.updated("users", ["b"]);
    r.changed("posts");
    expect(sent).toEqual([]); // not before the tick is over
    await idle();
    expect(sent).toEqual(['users;update;["a","b"]\nposts']);
  });

  test("changes made while a publish is under way go out together next", async () => {
    const sent: string[] = [];
    const gates: ReturnType<typeof deferred>[] = [];
    const { r } = await publisher((m) => {
      sent.push(m);

      const gate = deferred();
      gates.push(gate);
      return gate.promise;
    });

    r.updated("users", ["a"]);
    await idle();
    expect(sent).toEqual(['users;update;["a"]']);

    // the first publish is still on its way
    r.updated("users", ["b"]);
    r.updated("users", ["c"]);
    await idle();
    expect(sent).toHaveLength(1);

    gates[0]!.resolve();
    await idle();
    expect(sent).toEqual(['users;update;["a"]', 'users;update;["b","c"]']);

    gates[1]!.resolve();
    await idle();

    // idle again: the next change goes out on its own
    r.changed("posts");
    await idle();
    expect(sent.at(-1)).toBe("posts");
  });

  test.each([
    ["rejecting", () => Promise.reject(new Error("broker down"))],
    [
      "throwing",
      () => {
        throw new Error("broker down");
      },
    ],
  ])(
    "a %s publish is reported, and made up for with the next change or alone",
    async (_, failing) => {
      const sent: string[] = [];
      const unhandled: unknown[] = [];
      const onUnhandled = (e: unknown) => unhandled.push(e);
      process.on("unhandledRejection", onUnhandled);

      try {
        let fail = true;
        const { r, errors } = await publisher((m) =>
          fail ? failing() : void sent.push(m),
        );

        r.changed("users");
        await idle();
        expect(errors).toEqual(["pubsub publish failed: Error: broker down"]);

        fail = false;
        r.changed("posts");
        await until(() => sent.length > 0);
        const models = () => new Set(sent.join("\n").trim().split("\n"));
        expect(models()).toEqual(new Set(["users", "posts"]));

        // nothing else changes, and nobody knows which rows were missed
        fail = true;
        r.updated("comments", ["c1"]);
        await until(() => errors.length > 1);
        fail = false;
        sent.length = 0;
        await until(() => sent.length > 0);
        expect(models()).toEqual(new Set(["comments"]));
        expect(unhandled).toEqual([]);
        // an instance nobody holds is collected, with what it has to send
        r.close();
      } finally {
        process.off("unhandledRejection", onUnhandled);
      }
    },
  );

  test("a pubsub may be an instance of a class", async () => {
    class Broker implements PubSub {
      sent: string[] = [];

      publish(message: string) {
        this.sent.push(message);
      }

      subscribe() {
        return () => void this.sent.push("stopped");
      }
    }

    const { db } = await makeSeededDBInstanceForTest();
    const pubsub = new Broker();
    const r = await rumble({ db, pubsub });
    r.abilities.users.allow("read");
    r.implementObject({ table: "users" });
    r.implementQuery({ table: "users" });
    r.build();
    r.changed("users");
    await until(() => pubsub.sent.length > 0);
    expect(pubsub.sent[0]).toEndWith(":users");
    await r.close();
    expect(pubsub.sent.at(-1)).toBe("stopped");
  });
});

describe("postgresPubSub", () => {
  const pool = new Pool({ connectionString: url, max: 4 });
  afterAll(() => pool.end());

  let n = 0;
  // a quote in the name: the channel must be quoted as an identifier
  const freshChannel = () => `rumble "pubsub" ${process.pid}_${n++}`;

  test("delivers what is published on its channel, and only that", async () => {
    const channel = freshChannel();
    let listening: any;
    // the pool's own connection, kept to make it listen to a second channel
    const spy = {
      query: pool.query.bind(pool) as any,
      connect: async () => {
        listening = await pool.connect();
        return listening;
      },
    };

    const pubsub = postgresPubSub(spy, { channel });
    const got: string[] = [];
    const stop = (await pubsub.subscribe(
      (m) => got.push(m),
      () => {},
    )) as () => void;

    // the same connection hears another channel: not ours
    const other = `other_${process.pid}_${n++}`;
    await listening.query(`listen ${other}`);
    await pool.query("select pg_notify($1, $2)", [other, "x"]);
    // an empty payload carries nothing
    await pool.query("select pg_notify($1, '')", [channel]);
    await pubsub.publish("hello");
    await until(() => got.length > 0);
    expect(got).toEqual(["hello"]);
    await listening.query(`unlisten ${other}`);
    stop();
  });

  test("the default channel is rumble_changes", async () => {
    const pubsub = postgresPubSub(pool);
    const got: string[] = [];
    const stop = (await pubsub.subscribe(
      (m) => got.push(m),
      () => {},
    )) as () => void;
    await pool.query("select pg_notify('rumble_changes', 'default')");
    await until(() => got.includes("default"));
    stop();
  });

  test("stopping unlistens and gives the connection back", async () => {
    const channel = freshChannel();
    let listening: any;
    const spy = {
      query: pool.query.bind(pool) as any,
      connect: async () => {
        listening = await pool.connect();
        return listening;
      },
    };

    const pubsub = postgresPubSub(spy, { channel });
    const stop = (await pubsub.subscribe(
      () => {},
      () => {},
    )) as () => void;
    const total = pool.totalCount;
    // one connection is reserved for listening
    expect(pool.idleCount).toBe(total - 1);

    const channels = async () =>
      (
        (await listening.query("select pg_listening_channels() as c")) as {
          rows: { c: string }[];
        }
      ).rows.map((r) => r.c);

    expect(await channels()).toEqual([channel]);

    stop();
    // released after unlisten: every connection is idle again
    await until(() => pool.idleCount === total);
    expect(await channels()).toEqual([]);
  });

  test("a stopped subscriber hears nothing once its connection is reused", async () => {
    // one connection, so the second subscriber surely gets the first one's
    const single = new Pool({ connectionString: url, max: 1 });
    let listening: any;
    const channel = freshChannel();
    // publishing goes through the other pool: the one connection listens
    const pubsub = postgresPubSub(
      {
        query: pool.query.bind(pool) as any,
        connect: async () => {
          listening = await single.connect();
          return listening;
        },
      },
      { channel },
    );

    const first: string[] = [];
    const stop = (await pubsub.subscribe(
      (m) => first.push(m),
      () => {},
    )) as () => void;
    stop();
    await until(() => single.idleCount === 1);

    const second: string[] = [];
    const stop2 = (await pubsub.subscribe(
      (m) => second.push(m),
      () => {},
    )) as () => void;
    try {
      await pubsub.publish("after");
      await until(() => second.includes("after"));
      expect(first).toEqual([]);
      // the pool's connection is as it was before
      expect(listening.listenerCount("notification")).toBe(1);
    } finally {
      stop2();
      await until(() => single.idleCount === 1);
      await single.end();
    }
  });

  describe("a lost Postgres connection", () => {
    const drop = (channel: string) =>
      pool.query(
        "select pg_terminate_backend(pid) from pg_stat_activity where query = $1",
        [`listen "${channel.replaceAll('"', '""')}"`],
      );

    test("is reported to rumble, which can subscribe again", async () => {
      const channel = freshChannel();
      const pubsub = postgresPubSub(pool, { channel });
      const errors: unknown[] = [];
      const stopLost = await pubsub.subscribe(
        () => {},
        (e) => errors.push(e),
      );

      await drop(channel);
      await until(() => errors.length > 0);
      expect(errors).toHaveLength(1);
      // the pool closed the broken connection
      await until(() => pool.idleCount === pool.totalCount);

      const got: string[] = [];
      const stop = await pubsub.subscribe(
        (m) => got.push(m),
        () => {},
      );

      // nothing left to stop: the new subscription stays
      await (stopLost as () => void)();
      await pubsub.publish("again");
      await until(() => got.length > 0);
      expect(got).toEqual(["again"]);
      await (stop as () => void)();
    });

    test("subscriptions catch up on what they missed", async () => {
      const channel = freshChannel();
      const errors: string[] = [];
      const { db, data } = await makeSeededDBInstanceForTest();
      const r = await rumble({
        db,
        pubsub: postgresPubSub(pool, { channel }),
        onError: (m) => errors.push(m),
      });

      r.abilities.comments.allow("read");
      r.implementObject({ table: "comments", refName: "Comment" });
      r.implementQuery({ table: "comments" });

      const { id } = data.comments[0]!;
      const sub = r.subscribe(
        { query: `subscription { comment(id: "${id}") { text } }` },
        {},
      );

      await sub.next();
      await new Promise((r) => setTimeout(r, 100));

      // nobody announces this write
      const next = sub.next();
      await db
        .update(schema.comments)
        .set({ text: "missed" })
        .where(eq(schema.comments.id, id));
      await drop(channel);

      expect((await next).value).toEqual({
        data: { comment: { text: "missed" } },
      });
      expect(errors).toHaveLength(1);
      expect(errors[0]).toStartWith("pubsub connection failed:");

      await sub.return!();
      await r.close();
      await until(() => pool.idleCount === pool.totalCount);
    });

    test("a failed listen gives the connection back", async () => {
      const released: unknown[] = [];
      const client = {
        query: () => Promise.reject(new Error("no listen")),
        on: () => {},
        off: () => {},
        release: (error?: Error) => released.push(error?.message),
      };

      const pubsub = postgresPubSub({
        query: client.query,
        connect: async () => client,
      });

      expect(
        (async () =>
          pubsub.subscribe(
            () => {},
            () => {},
          ))(),
      ).rejects.toThrow("no listen");
      await until(() => released.length > 0);
      expect(released).toEqual(["no listen"]);
    });
  });
});

describe("redisPubSub", () => {
  // Redis is not part of the test setup: these stand in for the two client
  // libraries, modelling how each one delivers messages.

  /**
   * node-redis v4+: `isOpen`, and `subscribe` takes the listener. It emits
   * events, too, but none for messages.
   */
  function nodeRedis() {
    const listeners = new Map<
      string,
      (message: string, channel: string) => void
    >();

    const calls: unknown[][] = [];

    return {
      calls,
      isOpen: true,
      on: () => {},
      off: () => {},
      publish: (channel: string, message: string) => {
        calls.push(["publish", channel, message]);
        listeners.get(channel)?.(message, channel);
      },
      subscribe: async (
        channel: string,
        listener?: (message: string, channel: string) => void,
      ) => {
        calls.push(["subscribe", channel, typeof listener]);

        if (listener) {
          listeners.set(channel, listener);
        }
      },
      unsubscribe: (channel: string) => {
        calls.push(["unsubscribe", channel]);
        listeners.delete(channel);
      },
      deliver: (channel: string, message: string) =>
        listeners.get(channel)?.(message, channel),
    };
  }

  /**
   * ioredis: `subscribe(channel)`, messages of every channel as "message" events.
   */
  function ioredis() {
    const handlers: ((channel: string, message: string) => void)[] = [];
    const subscribed = new Set<string>();
    const calls: unknown[][] = [];

    return {
      calls,
      publish: (channel: string, message: string) => {
        calls.push(["publish", channel, message]);
      },
      subscribe: async (channel: string, listener?: unknown) => {
        calls.push(["subscribe", channel, typeof listener]);
        subscribed.add(channel);
      },
      unsubscribe: (channel: string) => {
        calls.push(["unsubscribe", channel]);
        subscribed.delete(channel);
      },
      on: (_event: "message", handler: (c: string, m: string) => void) => {
        handlers.push(handler);
      },
      off: (_event: "message", handler: (c: string, m: string) => void) => {
        handlers.splice(handlers.indexOf(handler), 1);
      },
      deliver: (channel: string, message: string) => {
        for (const h of handlers) {
          h(channel, message);
        }
      },
    };
  }

  test("node-redis: publishes on the channel, subscribes with a listener", async () => {
    const publisher = nodeRedis();
    const subscriber = nodeRedis();
    const pubsub = redisPubSub({ publisher, subscriber, channel: "chan" });
    const got: string[] = [];
    const stop = (await pubsub.subscribe(
      (m) => got.push(m),
      () => {},
    )) as () => void;
    expect(subscriber.calls).toEqual([["subscribe", "chan", "function"]]);

    await pubsub.publish("m1");
    expect(publisher.calls).toEqual([["publish", "chan", "m1"]]);
    subscriber.deliver("chan", "m1");
    expect(got).toEqual(["m1"]);

    stop();
    expect(subscriber.calls.at(-1)).toEqual(["unsubscribe", "chan"]);
    subscriber.deliver("chan", "m2");
    expect(got).toEqual(["m1"]);
  });

  test("ioredis: listens to message events, keeping its own channel's", async () => {
    const publisher = ioredis();
    const subscriber = ioredis();
    const pubsub = redisPubSub({ publisher, subscriber });
    const got: string[] = [];
    const stop = (await pubsub.subscribe(
      (m) => got.push(m),
      () => {},
    )) as () => void;
    // no listener argument: ioredis would ignore it
    expect(subscriber.calls).toEqual([
      ["subscribe", "rumble_changes", "undefined"],
    ]);

    subscriber.deliver("something_else", "not ours");
    subscriber.deliver("rumble_changes", "ours");
    expect(got).toEqual(["ours"]);

    await pubsub.publish("out");
    expect(publisher.calls).toEqual([["publish", "rumble_changes", "out"]]);
    stop();
    expect(subscriber.calls.at(-1)).toEqual(["unsubscribe", "rumble_changes"]);
    subscriber.deliver("rumble_changes", "too late");
    expect(got).toEqual(["ours"]);
  });

  test("ioredis: a failed subscribe leaves no listener behind", async () => {
    const got: string[] = [];
    const subscriber = {
      ...ioredis(),
      subscribe: () => Promise.reject(new Error("no connection")),
    };

    const pubsub = redisPubSub({ publisher: ioredis(), subscriber });
    const subscribed = async () =>
      pubsub.subscribe(
        (m) => got.push(m),
        () => {},
      );

    await expect(subscribed()).rejects.toThrow("no connection");
    subscriber.deliver("rumble_changes", "nobody waits for it");
    expect(got).toEqual([]);
  });
});

describe("an instance with a pubsub", () => {
  async function setup(pubsub: PubSub, onError?: (m: string) => void) {
    const seeded = await makeSeededDBInstanceForTest();
    const { db, data } = seeded;
    const r = await rumble({
      db,
      pubsub,
      subscriptionDebounceMs: 0,
      onError: onError ? (m) => onError(m) : undefined,
    });

    r.abilities.comments.allow("read");
    r.implementObject({ table: "comments", refName: "Comment" });
    r.implementQuery({ table: "comments" });
    return { r, db, data };
  }

  /**
   * A pubsub recording what is published, delivering what the test says.
   */
  function manual() {
    const published: string[] = [];
    let deliver: (m: string) => void = () => {};
    let stopped = 0;
    const pubsub: PubSub = {
      publish: (m) => void published.push(m),
      subscribe: (onMessage) => {
        deliver = onMessage;

        return () => {
          stopped++;
        };
      },
    };

    return {
      pubsub,
      published,
      deliver: (m: string) => deliver(m),
      stopped: () => stopped,
    };
  }

  test("announced row changes are published with this instance's id", async () => {
    const broker = manual();
    const { r } = await setup(broker.pubsub);
    r.build();
    r.inserted("comments", ["c1"]);
    r.updated("comments", ["c2"]);
    r.deleted("comments", ["c3"]);
    await until(() => broker.published.length > 0);
    expect(broker.published).toHaveLength(1);

    const [message] = broker.published;
    const instance = message!.slice(0, message!.indexOf(":"));
    expect(instance).toMatch(/^[6-9B-DGHJ-NP-RTWb-dghjkmnp-rtwz]{30}$/);

    expect(message!.slice(instance.length + 1).split("\n")).toEqual([
      'comments;insert;["c1"]',
      'comments;update;["c2"]',
      'comments;delete;["c3"]',
    ]);
  });

  test("changes announced before the fields are declared reach the others", async () => {
    const broker = manual();
    const { r } = await setup(broker.pubsub);
    r.changed("users");
    r.updated("comments", ["c1"]);
    await until(() => broker.published.length > 0);

    // the API is not built yet, so it can still change
    r.queryField("late", { type: "Int", resolve: () => 1 });
    const { data } = await r.execute({ query: "{ late }" }, {});
    expect(data).toEqual({ late: 1 });

    r.updated("comments", ["c2"]);
    await until(() => broker.published.length > 1);
    const [early, later] = broker.published.map((m) => m.split(":"));
    expect(early![0]).toBe(later![0]!);
    expect(early![1]).toBe('users\ncomments;update;["c1"]');
    expect(later![1]).toBe('comments;update;["c2"]');
  });

  test("a delete announced that early counts as one of any rows", async () => {
    const broker = manual();
    const { r, data } = await setup(broker.pubsub);
    r.deleted("users", [data.users[0]!.id]);
    await until(() => broker.published.length > 0);

    // Postgres may have deleted rows of the others along
    const changes = broker.published.join("\n").split(/[:\n]/);
    expect(changes).toContain("comments");
    expect(changes).toContain("posts");
  });

  test("messages of other instances re-run subscriptions, its own and malformed ones do not", async () => {
    const broker = manual();
    const { r, db, data } = await setup(broker.pubsub);
    // learn this instance's id from what it publishes
    r.changed("users");
    await until(() => broker.published.length > 0);

    const own = broker.published[0]!.split(":")[0]!;

    const comment = data.comments[0]!;
    const sub = r.subscribe(
      { query: `subscription { comment(id: "${comment.id}") { text } }` },
      {},
    );

    expect((await sub.next()).value).toEqual({
      data: { comment: { text: comment.text } },
    });

    // a new query subscription checks once more right after it starts; let
    // that pass before the write below
    await new Promise((r) => setTimeout(r, 100));

    const next = sub.next();
    let seen: any;
    next.then((v) => (seen = v.value));

    // a write outside rumble, then announcements that must not re-run it
    await db
      .update(schema.comments)
      .set({ text: "outside" })
      .where(eq(schema.comments.id, comment.id));

    broker.deliver(`${own}:comments`);
    broker.deliver("comments"); // no instance
    broker.deliver(":comments"); // empty instance
    await new Promise((r) => setTimeout(r, 150));
    expect(seen).toBeUndefined();

    broker.deliver("another-instance:comments");

    expect((await next).value).toEqual({
      data: { comment: { text: "outside" } },
    });

    await sub.return!();
  });

  test("close stops listening", async () => {
    const broker = manual();
    const { r } = await setup(broker.pubsub);
    r.build();
    expect(broker.stopped()).toBe(0);
    await r.close();
    expect(broker.stopped()).toBe(1);
  });

  test("close ends the attempts to subscribe again", async () => {
    let attempts = 0;
    const { r } = await setup(
      {
        publish: () => {},
        subscribe: () => {
          attempts++;
          throw new Error("no broker");
        },
      },
      () => {},
    );

    r.build();
    await until(() => attempts === 2);
    await r.close();
    await new Promise((r) => setTimeout(r, 700));
    expect(attempts).toBe(2);
  });

  test.each([
    ["rejecting", () => Promise.reject(new Error("no broker"))],
    [
      "throwing",
      () => {
        throw new Error("no broker");
      },
    ],
  ])(
    "a %s subscribe is reported, and close still works",
    async (_, subscribe) => {
      const errors: string[] = [];
      const { r } = await setup({ publish: () => {}, subscribe }, (m) =>
        errors.push(m),
      );

      r.build();
      await until(() => errors.length > 0);
      expect(errors).toEqual(["pubsub subscribe failed: Error: no broker"]);
      await r.close();
    },
  );
});
