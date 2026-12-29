// App-shaped fixtures for what CHASE leans on: a whole conference following
// one query subscription, servers linked by query subscriptions with a machine token, rules
// reaching rows through several relations, and pages that send many
// operations at once while rendering on the server.

import { afterAll, describe, expect, test } from "bun:test";
import { serve } from "../serve";
import { conferenceApp, MACHINE_TOKEN } from "./conference";

const apps: { close(): Promise<void> }[] = [];
afterAll(async () => {
  for (const a of apps) {
    await a.close();
  }
});

async function app(options?: Parameters<typeof conferenceApp>[0]) {
  const a = await conferenceApp(options);
  apps.push(a);
  return a;
}

const post = (
  r: { handle(req: Request): Promise<Response> },
  token: string,
  query: string,
  accept = "application/json",
) =>
  r.handle(
    new Request("http://app/graphql", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        accept,
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({ query }),
    }),
  );

async function take<T>(it: AsyncIterator<T>, n: number, ms = 5000) {
  const out: T[] = [];
  const timeout = new Promise<never>((_, reject) =>
    setTimeout(() => reject(new Error(`got ${out.length} of ${n}`)), ms),
  );

  while (out.length < n) {
    const next = await Promise.race([it.next(), timeout]);
    if (next.done) {
      break;
    }

    out.push(next.value);
  }

  return out;
}

/**
 * Whether the iterator yields within `ms`.
 */
async function yields<T>(it: AsyncIterator<T>, ms = 300) {
  return Promise.race([
    it.next().then(() => true),
    new Promise<boolean>((r) => setTimeout(() => r(false), ms)),
  ]);
}

describe("deep per-row rules", async () => {
  const a = await app();
  const me = "user-0-10"; // a delegate of conference 0
  const run = async (query: string, userId = me) => {
    const res: any = await a.r.execute({ query }, { userId });
    expect(res.errors).toBeUndefined();
    return res.data;
  };

  test("rules through three relations keep other conferences out", async () => {
    const data = await run(
      "{ conferences { id committees { id notes { id authorId private } } } }",
    );

    expect(data.conferences.map((c: any) => c.id)).toEqual(["conf-0"]);

    const notes = data.conferences[0].committees.flatMap((c: any) => c.notes);
    // the public notes of every committee, none of the private ones
    expect(notes.length).toBe(10);
    expect(notes.every((n: any) => !n.private)).toBe(true);

    const all = await run("{ notes { id } }");
    expect(all.notes.length).toBe(10);
  });

  test("the author of a private note sees it", async () => {
    const data = await run("{ notes { id private } }", "user-0-1");
    expect(data.notes.filter((n: any) => n.private).length).toBe(5);
  });

  test("masks per row: email only for yourself", async () => {
    const data = await run(
      '{ users(where: { id: { in: ["user-0-10", "user-0-11", "user-1-10"] } }, orderBy: { id: asc }) { id name email } }',
    );

    // someone of another conference stays out, a neighbour shows without email
    expect(data.users.map((u: any) => u.id)).toEqual([
      "user-0-10",
      "user-0-11",
    ]);

    expect(data.users[0].email).toBe("user-0-10@example.com");
    expect(data.users[1].email).toBeNull();
  });

  test("one statement per read, planned fast", async () => {
    const before = a.statements.length;
    await run(
      "{ conferences { committees { speakers { user { name } } notes { text author { name } } } members { role user { name } } } }",
    );

    const sent = a.statements.slice(before);
    expect(sent.length).toBe(1);

    // the old library needed resolveRelationalRules for nested EXISTS:
    // Postgres spent ~100 MB planning them
    const explained = await a.pool.query(
      `explain (analyze, summary, format json) ${sent[0]}`,
      a.values[before] as unknown[],
    );

    const plan = explained.rows[0]["QUERY PLAN"][0];
    console.log(
      `deep rules: planned in ${plan["Planning Time"]} ms, ran in ${plan["Execution Time"]} ms`,
    );

    expect(plan["Planning Time"]).toBeLessThan(50);
    expect(plan["Execution Time"]).toBeLessThan(50);
  });

  test("delegates can't add speakers, chairs can", async () => {
    const add = (userId: string) =>
      a.r.execute(
        {
          query:
            'mutation { addSpeaker(committeeId: "com-0-0", userId: "user-0-10") }',
        },
        { userId },
      ) as Promise<any>;

    expect((await add(me)).errors?.[0]?.message).toBeDefined();
    expect((await add("user-0-2")).errors).toBeUndefined();
    // and no chair of another conference
    expect((await add("user-1-2")).errors?.[0]?.message).toBeDefined();
  });
});

describe("a conference following one query subscription", async () => {
  const delegates = 200;
  const a = await app({ conferences: 1, perConference: delegates + 6 });
  const query =
    'subscription { committees(where: { id: { eq: "com-0-0" } }) { id speakers { userId } } }';

  test(`${delegates} delegates see a new speaker`, async () => {
    const subs = Array.from({ length: delegates }, (_, i) =>
      a.r.subscribe({ query }, { userId: `user-0-${i + 6}` }),
    );

    for (const s of await Promise.all(subs.map((s) => take(s, 1)))) {
      expect((s[0] as any).data.committees[0].speakers).toEqual([]);
    }

    const before = a.statements.length;
    const started = performance.now();
    const res: any = await a.r.execute(
      {
        query:
          'mutation { addSpeaker(committeeId: "com-0-0", userId: "user-0-7") }',
      },
      { userId: "user-0-1" },
    );

    expect(res.errors).toBeUndefined();

    const updates = await Promise.all(subs.map((s) => take(s, 1)));
    const ms = performance.now() - started;
    for (const [u] of updates) {
      expect((u as any).data.committees[0].speakers).toEqual([
        { userId: "user-0-7" },
      ]);
    }

    const reads = a.statements
      .slice(before)
      .filter((s) => s.includes("json_agg"));

    console.log(
      `fan-out: ${delegates} delegates updated in ${ms.toFixed(0)} ms, ${reads.length} reads, ${a.r.sharedSubscriptionGroups()} groups`,
    );

    // every delegate is a group of its own (own context), but their runs are
    // batched: without batching this is one read per delegate
    expect(reads.length).toBeGreaterThan(0);
    expect(reads.length).toBeLessThan(delegates / 4);

    for (const s of subs) {
      await s.return!();
    }
  }, 30_000);
});

describe("query subscriptions of several conferences at once", async () => {
  const a = await app({ conferences: 3, perConference: 20 });

  test("runs batched into one statement keep every caller's rows apart", async () => {
    const query = "subscription { speakers { committeeId } }";
    const people = ["user-0-10", "user-0-11", "user-1-10", "user-2-10"];
    const subs = people.map((userId) => a.r.subscribe({ query }, { userId }));
    for (const s of subs) {
      await take(s, 1);
    }

    const before = a.statements.length;
    // one speaker in each of the first two conferences, at once
    await Promise.all(
      ["0", "1"].map((c) =>
        a.r.execute(
          {
            query: `mutation { addSpeaker(committeeId: "com-${c}-0", userId: "user-${c}-12") }`,
          },
          { userId: `user-${c}-1` },
        ),
      ),
    );

    const seen = (
      await Promise.all(subs.slice(0, 3).map((s) => take(s, 1)))
    ).map(([r]) => (r as any).data.speakers.map((x: any) => x.committeeId));

    expect(seen).toEqual([["com-0-0"], ["com-0-0"], ["com-1-0"]]);
    // conference 2 got no speaker: its delegate hears nothing
    expect(await yields(subs[3]!)).toBe(false);

    expect(
      a.statements.slice(before).some((s) => s.includes("rumble_batch")),
    ).toBe(true);

    for (const s of subs) {
      await s.return!();
    }
  });
});

describe("servers linked by query subscriptions", async () => {
  // the main app, served over HTTP
  const main = await app({ conferences: 1, perConference: 10 });
  const server = await serve(main.r.handle);
  // a second app keeps a copy of the speakers list, fed by a query subscription on
  // the main app it reads with a machine token
  const mirror = await app({ conferences: 1, perConference: 10 });
  afterAll(() => server.stop());

  test("a change on the main app reaches the clients of the second", async () => {
    const res = await fetch(`${server.url}/graphql`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        accept: "text/event-stream",
        authorization: `Bearer ${MACHINE_TOKEN}`,
      },
      body: JSON.stringify({
        query:
          "subscription { speakers(orderBy: { id: asc }) { id committeeId userId position } }",
      }),
    });

    expect(res.status).toBe(200);

    const reader = res.body!.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    let stopped = false;
    // the link: copy every result into the second app's own table
    const link = (async () => {
      while (!stopped) {
        const { value, done } = await reader.read();
        if (done) {
          return;
        }

        buffer += decoder.decode(value);

        let end = buffer.indexOf("\n\n");
        while (end >= 0) {
          const event = buffer.slice(0, end);
          buffer = buffer.slice(end + 2);
          end = buffer.indexOf("\n\n");

          const data = event.split("\n").find((l) => l.startsWith("data: "));
          if (!event.startsWith("event: next") || !data) {
            continue;
          }

          const rows = JSON.parse(data.slice(6)).data.speakers;
          await mirror.db.transaction(async (tx) => {
            await tx.delete(mirror.schema.speakers);

            if (rows.length) {
              await tx.insert(mirror.schema.speakers).values(rows);
            }
          });

          mirror.r.changed("speakers");
        }
      }
    })();

    // a delegate's client on the second app
    const sub = mirror.r.subscribe(
      { query: "subscription { speakers { userId } }" },
      { userId: "user-0-8" },
    );

    expect(((await take(sub, 1))[0] as any).data.speakers).toEqual([]);

    // the machine token reads, a plain request without it doesn't
    const anonymous: any = await (
      await post(main.r, "", "{ speakers { id } }")
    ).json();

    expect(anonymous.data.speakers).toEqual([]);

    const added: any = await (
      await post(
        main.r,
        "user-0-1",
        'mutation { addSpeaker(committeeId: "com-0-1", userId: "user-0-9") }',
      )
    ).json();

    expect(added.errors).toBeUndefined();

    const [next] = (await take(sub, 1)) as any[];
    expect(next.data.speakers).toEqual([{ userId: "user-0-9" }]);

    stopped = true;
    await reader.cancel();
    await link.catch(() => {});
    await sub.return!();
  });
});

describe("server-side rendering with many operations", async () => {
  const a = await app();
  // what a page load sends: one request per operation, all at once
  const page = [
    "{ conferences { id name } }",
    "{ committees { id name } }",
    "{ members { id role } }",
    "{ users { id name } }",
    "{ notes { id text } }",
    "{ speakers { id } }",
    ...Array.from(
      { length: 4 },
      (_, k) =>
        `{ committees(where: { id: { eq: "com-0-${k}" } }) { id speakers { id user { name } } notes { text } } }`,
    ),
  ];

  test("a page of operations", async () => {
    const load = () =>
      Promise.all(
        Array.from({ length: 3 }, () => page)
          .flat()
          .map(
            async (q) =>
              (await post(a.r, "user-0-10", q)).json() as Promise<any>,
          ),
      );

    await load();

    const contextsBefore = a.contexts();
    const before = a.statements.length;
    const started = performance.now();
    const results = await load();
    const ms = performance.now() - started;
    for (const res of results) {
      expect(res.errors).toBeUndefined();
    }

    expect(a.contexts() - contextsBefore).toBe(results.length);
    // each operation is one statement at most, as equal ones share theirs: no
    // per-level or per-row queries
    expect(a.statements.length - before).toBeLessThanOrEqual(results.length);
    console.log(`ssr: ${results.length} operations in ${ms.toFixed(0)} ms`);
  });
});
