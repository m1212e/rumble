import { afterAll, describe, expect, test } from "bun:test";
import { eq } from "drizzle-orm";
import { Pool } from "pg";
import { type PubSub, postgresPubSub, RumbleError, rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";
import { openSocket } from "./openSocket";
import { until } from "./until";

const url =
  process.env.DATABASE_URL ??
  "postgresql://postgres:postgres@localhost:5432/postgres";

/**
 * The replication slots of these tests. One that stays holds back Postgres' WAL
 * until the disk is full, so they go also when a test fails.
 */
const slots: string[] = [];

afterAll(async () => {
  const pool = new Pool({ connectionString: url, max: 1 });
  for (const slot of slots) {
    // the feed may be reading it right now
    await until(async () => {
      const dropped = await pool
        .query("select pg_drop_replication_slot($1)", [slot])
        .catch((error) => error.message);
      return typeof dropped !== "string" || dropped.includes("does not exist");
    });
  }

  await pool.end();
});

async function setup(
  options: {
    changeFeed?: { slot: string; intervalMs: number };
    pubsub?: PubSub;
    db?: Awaited<ReturnType<typeof makeSeededDBInstanceForTest>>;
  } = {},
) {
  const seeded = options.db ?? (await makeSeededDBInstanceForTest());
  const { db, data } = seeded;
  const me = data.users[0]!;
  const r = await rumble({
    db,
    context: () => ({ userId: me.id }),
    pubsub: options.pubsub,
    changeFeed: options.changeFeed,
  });

  r.abilities.users.allow("read");
  r.abilities.comments.allow(["read", "update", "create", "delete"]);

  // posts of your own only
  r.abilities.posts.allow("read").when(({ context: { userId } }) => ({
    where: (p) => p.ownerId.eq(userId),
  }));

  r.implementObject({ table: "comments", refName: "Comment" });
  r.implementObject({ table: "posts", refName: "Post" });
  r.implementObject({ table: "users", refName: "User" });
  r.implementQuery({ table: "comments" });
  r.implementQuery({ table: "posts" });
  r.implementQuery({ table: "users" });

  r.mutationField("setCommentText", {
    type: "Int",
    args: { id: "String", text: "String" },
    resolve: async ({ args, guarded: tools }) =>
      (
        await tools.comments.update({
          where: (c) => c.id.eq(args.id),
          set: { text: args.text },
        })
      ).length,
  });

  return { r, db, data, me, seeded, statements: seeded.statements };
}

/**
 * Reads that `yields` gave up waiting for. They still get the next result.
 */
const waiting = new WeakMap<
  AsyncIterator<unknown>,
  Promise<IteratorResult<any>>
>();

/**
 * Reads the next result, or goes on with the read `yields` left waiting.
 */
function read<T>(it: AsyncIterator<T>): Promise<IteratorResult<T>> {
  const next = waiting.get(it) ?? it.next();
  waiting.delete(it);
  return next;
}

/**
 * Collects the next `n` results of a subscription, failing after `ms`.
 */
async function take<T>(
  it: AsyncIterator<T>,
  n: number,
  ms = 3000,
): Promise<T[]> {
  const out: T[] = [];
  const timeout = new Promise<never>((_, reject) =>
    setTimeout(() => reject(new Error(`got ${out.length} of ${n}`)), ms),
  );

  while (out.length < n) {
    const next = await Promise.race([read(it), timeout]);
    if (next.done) {
      break;
    }

    out.push(next.value);
  }

  return out;
}

/**
 * Resolves to true if the subscription yields within `ms`.
 */
async function yields(it: AsyncIterator<unknown>, ms = 300) {
  const next = read(it);
  const yielded = await Promise.race([
    next.then(() => true),
    new Promise<boolean>((r) => setTimeout(() => r(false), ms)),
  ]);

  if (!yielded) {
    waiting.set(it, next);
  }

  return yielded;
}

/**
 * Waits until no statement was sent for `quietMs` (at most `maxMs`).
 */
async function settled(statements: string[], quietMs = 150, maxMs = 5000) {
  const until = Date.now() + maxMs;
  let seen = -1;
  while (seen !== statements.length && Date.now() < until) {
    seen = statements.length;
    await new Promise((done) => setTimeout(done, quietMs));
  }
}

describe("query subscriptions", async () => {
  test("a single entity follows updates made through mutations", async () => {
    const { r, data, me } = await setup();
    const comment = data.comments[0]!;
    const sub = r.subscribe(
      { query: `subscription { comment(id: "${comment.id}") { id text } }` },
      { userId: me.id },
    );

    const [first] = await take(sub, 1);
    expect(first).toEqual({
      data: { comment: { id: comment.id, text: comment.text } },
    });

    for (const text of ["one", "two"]) {
      const res: any = await r.execute(
        {
          query: `mutation { setCommentText(id: "${comment.id}", text: "${text}") }`,
        },
        { userId: me.id },
      );

      expect(res.errors).toBeUndefined();

      const [next] = await take(sub, 1);
      expect(next).toEqual({ data: { comment: { id: comment.id, text } } });
    }

    await sub.return!();
  });

  test("lists follow inserts and deletes, and skip unchanged results", async () => {
    const { r, db, data, me } = await setup();
    const post = data.posts[0]!;
    const query = `subscription { comments(where: { postId: { eq: "${post.id}" } }, orderBy: { id: asc }) { id } }`;
    const sub = r.subscribe({ query }, { userId: me.id });
    const [first] = (await take(sub, 1)) as any[];
    expect(first.errors).toBeUndefined();

    const before = first.data.comments.length;

    // a change elsewhere in the table that leaves the result alone
    r.changed("comments");
    expect(await yields(sub)).toBe(false);

    const r2: any = await r.execute(
      {
        query: `mutation { setCommentText(id: "${data.comments.find((c) => c.postId !== post.id)!.id}", text: "x") }`,
      },
      { userId: me.id },
    );

    expect(r2.errors).toBeUndefined();
    expect(await yields(sub)).toBe(false);
    await sub.return!();

    // writes outside rumble are announced with changed()
    const sub2 = r.subscribe({ query }, { userId: me.id });
    await take(sub2, 1);

    await db
      .insert(schema.comments)
      .values({ id: "zzz", text: "raw", postId: post.id, ownerId: me.id });

    r.changed("comments");

    const [after] = (await take(sub2, 1)) as any[];
    expect(after.data.comments.length).toBe(before + 1);
    await db.delete(schema.comments).where(eq(schema.comments.id, "zzz"));
    r.changed("comments");

    const [removed] = (await take(sub2, 1)) as any[];
    expect(removed.data.comments.length).toBe(before);
    await sub2.return!();
  });

  test("changes with ids re-run only the query subscriptions they concern", async () => {
    const { r, db, data, me } = await setup();
    const [mine, other] = data.comments;
    const single = r.subscribe(
      { query: `subscription { comment(id: "${mine!.id}") { text } }` },
      { userId: me.id },
    );

    await take(single, 1);

    const list = r.subscribe(
      {
        query: `subscription { comments(where: { text: { eq: "picked" } }) { id } }`,
      },
      { userId: me.id },
    );

    const [empty] = (await take(list, 1)) as any[];
    expect(empty.data.comments).toEqual([]);

    // another row: the single query doesn't hold it, so it does not run
    await db
      .update(schema.comments)
      .set({ text: "picked" })
      .where(eq(schema.comments.id, other!.id));

    r.updated("comments", [other!.id]);
    expect(await yields(single)).toBe(false);

    // but the row now passes the list's filter, so it enters
    const [entered] = (await take(list, 1)) as any[];
    expect(entered.data.comments).toEqual([{ id: other!.id }]);

    // a deleted row nobody holds changes nothing
    r.deleted("comments", ["not-there"]);
    expect(await yields(list)).toBe(false);

    await db
      .update(schema.comments)
      .set({ text: "mine" })
      .where(eq(schema.comments.id, mine!.id));

    r.updated("comments", [mine!.id]);

    const [next] = (await take(single, 1)) as any[];
    expect(next.data.comment.text).toBe("mine");
    await single.return!();
    await list.return!();
  });

  test("a second subscriber gets the current row, and no older one after it", async () => {
    const { r, db, data, statements } = await setup();
    const { id } = data.comments[0]!;
    const query = {
      query: `subscription { comment(id: "${id}") { text } }`,
    };

    const first = r.subscribe(query, { userId: "u" });
    await take(first, 1);
    await settled(statements);

    // rumble doesn't hear of this write
    await db
      .update(schema.comments)
      .set({ text: "new" })
      .where(eq(schema.comments.id, id));

    const second = r.subscribe(query, { userId: "u" });
    const [current] = (await take(second, 1)) as any[];
    expect(current.data.comment.text).toBe("new");
    expect(await yields(second)).toBe(false);

    await first.return!();
    await second.return!();
  });

  test("equal query subscriptions share one run per change", async () => {
    const { r, db, data, me, statements } = await setup();
    const other = data.users.find(
      (u) => u.id !== me.id && data.posts.some((p) => p.ownerId === u.id),
    )!;

    const mine = data.posts.find((p) => p.ownerId === me.id)!;
    const query = { query: "subscription { posts { id title } }" };
    // the same caller twice, and someone whose abilities resolve differently
    const subs = [
      r.subscribe(query, { userId: me.id }),
      r.subscribe(query, { userId: me.id }),
      r.subscribe(query, { userId: other.id }),
    ];

    for (const s of subs) {
      await take(s, 1);
    }

    expect(r.sharedSubscriptionGroups()).toBe(2);
    // the groups make their own first run after the members joined; let
    // them finish, or a change below lands before it and that run is new
    await settled(statements);

    // two changes within the debounce window: one run, one result each
    const before = statements.length;
    for (const title of ["first", "second"]) {
      await db
        .update(schema.posts)
        .set({ title })
        .where(eq(schema.posts.id, mine.id));

      r.updated("posts", [mine.id]);
    }

    for (const s of subs.slice(0, 2)) {
      const [next] = (await take(s, 1)) as any[];
      expect(next.data.posts.find((p: any) => p.id === mine.id).title).toBe(
        "second",
      );

      expect(await yields(s)).toBe(false);
    }

    expect(await yields(subs[2]!)).toBe(false);

    // dedupe would hide a second run with the same rows: count the runs.
    // One data read for both changes; the other group only checks (COUNT)
    // whether the row is in its scope, and it isn't
    const runs = statements
      .slice(before)
      .filter((s) => s.includes("json_agg") && s.includes('"posts_table"'));

    expect(runs.length).toBe(1);

    for (const s of subs) {
      await s.return!();
    }

    expect(r.sharedSubscriptionGroups()).toBe(0);
  });

  test("the change feed follows writes made outside rumble", async () => {
    const pool = new Pool({ connectionString: url, max: 1 });
    // needs wal_level = logical (dev.docker-compose.yml and CI set it)
    const wal = await pool.query("show wal_level");
    expect(wal.rows[0].wal_level).toBe("logical");

    const slot = `rumble_ts_feed_${process.pid}`;
    // also when the test fails: a slot keeps all WAL from then on
    slots.push(slot);
    const { r, db, data, me } = await setup({
      changeFeed: { slot, intervalMs: 50 },
    });

    const comment = data.comments[0]!;
    const sub = r.subscribe(
      { query: `subscription { comment(id: "${comment.id}") { text } }` },
      { userId: me.id },
    );

    await take(sub, 1);

    // the feed set up its slot (creating one waits for open transactions)
    for (let i = 0; i < 200; i++) {
      const found = await pool.query(
        "select 1 from pg_replication_slots where slot_name = $1 and confirmed_flush_lsn is not null",
        [slot],
      );

      if (found.rowCount) {
        break;
      }

      await new Promise((r) => setTimeout(r, 50));
    }

    // written past rumble and not announced
    await db
      .update(schema.comments)
      .set({ text: "from elsewhere" })
      .where(eq(schema.comments.id, comment.id));

    const [next] = (await take(sub, 1)) as any[];
    expect(next.data.comment.text).toBe("from elsewhere");
    await sub.return!();
    await pool.end();
  }, 20_000);

  test("subscription fields stream their own events", async () => {
    const { r, data, me } = await setup();
    r.subscriptionField("countdown", {
      type: "Int",
      args: { from: "Int" },
      subscribe: async function* ({ args: { from } }) {
        for (let i = from; i > 0; i--) {
          yield i;
        }
      },
    });

    const Comment = { table: "comments" as const, name: "Comment" };
    let stopped = false;
    r.subscriptionField("commentEvents", {
      type: Comment,
      subscribe: async function* () {
        try {
          // an event source; ends when the client stops
          while (true) {
            yield data.comments[0]!.id;
            await new Promise((resolve) => setTimeout(resolve, 20));
          }
        } finally {
          stopped = true;
        }
      },
    });

    const counts = r.subscribe(
      { query: "subscription { countdown(from: 3) }" },
      { userId: me.id },
    );

    const got = (await take(counts, 4).catch(() => [])) as any[];
    expect(got.map((g) => g.data.countdown)).toEqual([3, 2, 1]);

    const events = r.subscribe(
      { query: "subscription { commentEvents { id text } }" },
      { userId: me.id },
    );

    const [first] = (await take(events, 1)) as any[];
    expect(first.data.commentEvents.id).toBe(data.comments[0]!.id);
    await events.return!();
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(stopped).toBe(true);
  });

  test("a subscription field takes its events from any async iterable", async () => {
    const { r } = await setup();
    let calls = 0;
    const add = (name: string, subscribe: () => unknown) =>
      r.subscriptionField(name, { type: "Int", subscribe: subscribe as any });

    // connects first
    add("later", async () =>
      (async function* () {
        yield 1;
      })(),
    );

    // `next` returns no promise, but something to `await`
    add("thenable", () => ({
      [Symbol.asyncIterator]: () => ({
        next: () => ({
          // biome-ignore lint/suspicious/noThenProperty: that is the point
          then: (resolve: (result: unknown) => void) =>
            setTimeout(resolve, 5, { value: ++calls, done: calls > 2 }),
        }),
      }),
    }));

    add("list", () => [1, 2]);
    add("badNext", () => ({
      [Symbol.asyncIterator]: () => ({ next: () => 1 }),
    }));

    const events = async (name: string) => {
      const out: unknown[] = [];
      const query = `subscription { ${name} }`;
      for await (const { data, errors } of r.subscribe({ query }, {} as any)) {
        out.push(errors ? errors[0]!.extensions!.code : data[name]);
      }

      return out;
    };

    expect(await events("later")).toEqual([1]);
    expect(await events("thenable")).toEqual([1, 2]);
    expect(await events("list")).toEqual(["INTERNAL_SERVER_ERROR"]);
    expect(await events("badNext")).toEqual(["INTERNAL_SERVER_ERROR"]);
  });

  test("abilities apply to every result, and relations are watched too", async () => {
    const { r, db, data, me } = await setup();
    const sub = r.subscribe(
      { query: `subscription { user(id: "${me.id}") { posts { id title } } }` },
      { userId: me.id },
    );

    const [first] = (await take(sub, 1)) as any[];
    const own = data.posts.filter((p) => p.ownerId === me.id);
    expect(first.data.user.posts.length).toBe(own.length);

    // another user's post moves to me: now readable
    const other = data.posts.find((p) => p.ownerId !== me.id)!;
    await db
      .update(schema.posts)
      .set({ ownerId: me.id })
      .where(eq(schema.posts.id, other.id));

    r.changed("posts");

    const [next] = (await take(sub, 1)) as any[];
    expect(next.data.user.posts.length).toBe(own.length + 1);
    await sub.return!();
  });

  test("subscriptions over server-sent events", async () => {
    const { r, data } = await setup();
    const comment = data.comments[0]!;
    const body = JSON.stringify({
      query: `subscription { comment(id: "${comment.id}") { text } }`,
    });

    const request = (accept: string) =>
      new Request("http://localhost/graphql", {
        method: "POST",
        headers: { "content-type": "application/json", accept },
        body,
      });

    expect((await r.handle(request("application/json"))).status).toBe(406);

    const res = await r.handle(request("text/event-stream"));
    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toContain("text/event-stream");

    const reader = res.body!.getReader();
    const decoder = new TextDecoder();
    const read = async () => decoder.decode((await reader.read()).value);
    expect(res.headers.get("cache-control")).toBe("no-cache, no-transform");
    expect(await read()).toBe(":\n\n");
    expect(await read()).toBe(
      `event: next\ndata: ${JSON.stringify({ data: { comment: { text: comment.text } } })}\n\n`,
    );

    await r.execute(
      {
        query: `mutation { setCommentText(id: "${comment.id}", text: "sse") }`,
      },
      {} as any,
    );

    expect(await read()).toContain(`"text":"sse"`);
    await reader.cancel();
  });

  test("subscriptions over a WebSocket (graphql-transport-ws)", async () => {
    const { data, seeded } = await setup();
    const me = data.users[0]!;
    let revoked = false;
    // the context comes from the connection params, and is built again
    // before each run of a query subscription
    const r = await rumble({
      db: seeded.db,
      context: (_request, { connectionParams }) => {
        if (connectionParams?.token === "broken") {
          throw new Error("the session store is down");
        }

        if (connectionParams?.token !== "secret" || revoked) {
          throw new RumbleError("who are you?", { code: "UNAUTHENTICATED" });
        }

        return { userId: me.id };
      },
    });

    r.abilities.comments.allow(["read", "update"]);
    r.implementObject({ table: "comments", refName: "Comment" });
    r.implementQuery({ table: "comments" });

    const sent: any[] = [];
    let closed: [number, string] | undefined;
    let wake = () => {};
    const socket = {
      send: (data: string) => {
        sent.push(JSON.parse(data));
        wake();
      },
      close: (code?: number, reason?: string) => {
        closed = [code!, reason!];
        wake();
      },
    };

    const until = async (n: number) => {
      const deadline = Date.now() + 3000;
      while (sent.length < n && !closed && Date.now() < deadline) {
        await new Promise<void>((resolve) => {
          wake = resolve;
          setTimeout(resolve, 50);
        });
      }
    };

    const conn = openSocket(r, socket);
    conn.message(
      JSON.stringify({ type: "connection_init", payload: { token: "secret" } }),
    );

    await until(1);
    expect(sent[0]).toEqual({ type: "connection_ack" });

    const comment = data.comments[0]!;
    conn.message(
      JSON.stringify({
        type: "subscribe",
        id: "a",
        payload: {
          query: `subscription { comment(id: "${comment.id}") { text } }`,
        },
      }),
    );

    await until(2);

    expect(sent[1]).toEqual({
      type: "next",
      id: "a",
      payload: { data: { comment: { text: comment.text } } },
    });

    await seeded.db
      .update(schema.comments)
      .set({ text: "ws" })
      .where(eq(schema.comments.id, comment.id));

    r.changed("comments");
    await until(3);

    expect(sent[2]).toEqual({
      type: "next",
      id: "a",
      payload: { data: { comment: { text: "ws" } } },
    });

    // a revoked token ends the query subscription at its next run
    revoked = true;
    r.changed("comments");
    await until(4);
    expect(sent[3]).toMatchObject({ type: "error", id: "a" });

    conn.message(JSON.stringify({ type: "ping" }));
    await until(5);
    expect(sent[4]).toEqual({ type: "pong" });
    conn.close();

    // a refused connection is closed with 4403; when the server failed, the
    // client may try again
    for (const [token, code, reason] of [
      ["nope", 4403, "Forbidden"],
      ["broken", 1013, "Try again later"],
    ] as const) {
      closed = undefined;
      const refused = openSocket(r, { ...socket });
      refused.message(
        JSON.stringify({ type: "connection_init", payload: { token } }),
      );

      await until(99);
      expect(closed!).toEqual([code, reason]);
    }
  });

  test("changes reach other instances through a pubsub", async () => {
    // an in-memory broker standing in for Redis
    const listeners = new Set<(m: string) => void>();
    const memory: PubSub = {
      publish: (m) => {
        for (const l of listeners) {
          l(m);
        }
      },
      subscribe: (l) => {
        listeners.add(l);
        return () => listeners.delete(l);
      },
    };

    const a = await setup({ pubsub: memory });
    const b = await setup({ pubsub: memory, db: a.seeded });
    const comment = a.data.comments[0]!;
    const sub = b.r.subscribe(
      { query: `subscription { comment(id: "${comment.id}") { text } }` },
      { userId: a.me.id },
    );

    await take(sub, 1);

    await a.r.execute(
      {
        query: `mutation { setCommentText(id: "${comment.id}", text: "from a") }`,
      },
      {} as any,
    );

    const [next] = (await take(sub, 1)) as any[];
    expect(next.data.comment.text).toBe("from a");
    await sub.return!();
  });

  test("postgresPubSub carries changes with LISTEN/NOTIFY", async () => {
    const pool = new Pool({ connectionString: url, max: 4 });
    const channel = `rumble_test_${process.pid}_${Date.now()}`;
    const a = await setup({ pubsub: postgresPubSub(pool, { channel }) });
    const b = await setup({
      pubsub: postgresPubSub(pool, { channel }),
      db: a.seeded,
    });

    b.r.build();
    await new Promise((r) => setTimeout(r, 100)); // LISTEN is set up

    const comment = a.data.comments[0]!;
    const sub = b.r.subscribe(
      { query: `subscription { comment(id: "${comment.id}") { text } }` },
      { userId: a.me.id },
    );

    await take(sub, 1);

    await a.r.execute(
      {
        query: `mutation { setCommentText(id: "${comment.id}", text: "via pg") }`,
      },
      {} as any,
    );

    const [next] = (await take(sub, 1)) as any[];
    expect(next.data.comment.text).toBe("via pg");
    await sub.return!();
    await a.r.close();
    await b.r.close();
    await pool.end();
  });
});

test("a query subscription reads once when it opens, and once for a change", async () => {
  const own = await makeSeededDBInstanceForTest();
  const r = await rumble({ db: own.db });
  let asked = 0;
  r.abilities.users.allow("read").when(() => {
    asked++;
    return "allow";
  });

  r.implementObject({ table: "users" });
  r.implementQuery({ table: "users" });

  const reads = () =>
    own.statements.filter((sql) => sql.includes("json_agg")).length;

  const before = reads();
  const { id } = own.data.users[0]!;
  const sub = r.subscribe(
    { query: `subscription { user(id: "${id}") { firstName } }` },
    {},
  );

  await sub.next();
  // for the run it shares with equal ones from now on
  await Bun.sleep(300);
  expect(reads() - before).toBe(1);
  expect(asked).toBe(1);

  await own.db
    .update(schema.users)
    .set({ firstName: "Changed" })
    .where(eq(schema.users.id, id));

  r.updated("users", [id]);
  expect((await sub.next()).value.data.user.firstName).toBe("Changed");
  expect(reads() - before).toBe(2);
  await sub.return!();
});

describe("changes that can't matter to a query subscription", () => {
  test("a change of a row other than the ones a list names by id", async () => {
    const { r, db, data, me, statements } = await setup();
    const [named, other] = data.users;
    const sub = r.subscribe(
      {
        query: `subscription { users(where: { id: { eq: "${named!.id}" } }) { firstName } }`,
      },
      { userId: me.id },
    );

    await sub.next();
    await Bun.sleep(100);

    const before = statements.length;
    r.updated("users", [other!.id]);
    await Bun.sleep(200);
    expect(statements.slice(before)).toEqual([]);

    await db
      .update(schema.users)
      .set({ firstName: "Changed" })
      .where(eq(schema.users.id, named!.id));
    r.updated("users", [named!.id]);
    expect((await sub.next()).value.data.users[0].firstName).toBe("Changed");
    await sub.return!();
  });

  test("a row a list names by id appears once it exists", async () => {
    const { r, db, me } = await setup();
    const id = crypto.randomUUID();
    const sub = r.subscribe(
      {
        query: `subscription { users(where: { id: { eq: "${id}" } }) { firstName } }`,
      },
      { userId: me.id },
    );

    expect((await sub.next()).value.data.users).toEqual([]);
    await db
      .insert(schema.users)
      .values({ id, firstName: "New", lastName: "User", email: "new@x.de" });
    r.inserted("users", [id]);
    expect((await sub.next()).value.data.users).toEqual([{ firstName: "New" }]);
    await sub.return!();
  });

  test("what the rules of a relation read, while no row points there", async () => {
    const own = await makeSeededDBInstanceForTest();
    const r = await rumble({ db: own.db });
    const post = own.data.posts[0]!;
    const comment = own.data.comments[0]!;
    const author = comment.ownerId!;
    const point = async (ownerId: string | null) => {
      await own.db
        .update(schema.posts)
        .set({ ownerId })
        .where(eq(schema.posts.id, post.id));
      r.updated("posts", [post.id]);
    };
    const publish = async (published: boolean) => {
      await own.db
        .update(schema.comments)
        .set({ published })
        .where(eq(schema.comments.ownerId, author));
      r.updated("comments", [comment.id]);
    };

    r.abilities.posts.allow("read");
    r.abilities.users
      .allow("read")
      .when({ where: { comments: { published: true } } });
    r.implementObject({ table: "posts" });
    r.implementObject({ table: "users" });
    r.implementQuery({ table: "posts" });

    await point(null);
    const sub = r.subscribe(
      { query: `subscription { post(id: "${post.id}") { author { id } } }` },
      {},
    );
    const next = async () => (await sub.next()).value.data.post.author;

    expect(await next()).toBeNull();
    await Bun.sleep(100);

    const before = own.statements.length;
    await publish(false);
    await Bun.sleep(200);
    expect(
      own.statements.slice(before).filter((sql) => sql.startsWith("SELECT")),
    ).toEqual([]);

    // hidden, but named by the post: from now on the rule matters
    const shown = next();
    await point(author);
    await Bun.sleep(200);
    await publish(true);
    expect(await shown).toEqual({ id: author });

    const hidden = next();
    await publish(false);
    expect(await hidden).toBeNull();
    await sub.return!();
  });
});
