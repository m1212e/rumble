// The generated client against a real server on the engine.

import { afterAll, describe, expect, spyOn, test } from "bun:test";
import { mkdtemp, rm } from "node:fs/promises";
import { join } from "node:path";
import { rumble } from "../../lib/ts";
import { makeSeededDBInstanceForTest } from "../db/db";
import { serve } from "../serve";

process.env.NODE_ENV ??= "development";

describe("generated client", async () => {
  const { db, data } = await makeSeededDBInstanceForTest();
  const me = data.users[0]!;
  const r = await rumble({
    db,
    context: () => ({ userId: me.id }),
    subscriptionDebounceMs: 0,
  });

  r.abilities.users.allow("read");

  r.abilities.posts
    .allow(["read", "update"])
    .when(({ context: { userId } }) => ({
      where: (p) => p.ownerId.eq(userId),
    }));

  const Post = r.implementObject({ table: "posts" });
  r.implementObject({ table: "users" });
  r.implementQuery({ table: "posts" });
  r.implementQuery({ table: "users" });

  r.mutationField("retitle", {
    type: Post,
    args: { id: "ID", title: "String" },
    resolve: async ({ args, guarded: tools }) =>
      (
        await tools.posts.update({
          where: (p) => p.id.eq(args.id),
          set: { title: args.title },
        })
      )[0],
  });

  const Echo = r.objectType("Echo", {
    fields: {
      text: "String",
      at: { type: "DateTime", nullable: true },
      days: [["Date"]],
      big: "BigInt",
    },
  });

  r.queryField("echo", {
    type: Echo,
    args: {
      text: "String",
      at: { type: "DateTime", nullable: true },
      days: [["Date"]],
      big: "BigInt",
    },
    resolve: ({ args }) => args,
  });

  const server = await serve(r.handle);
  // inside the package, so the generated code finds its dependencies
  const dir = await mkdtemp(join(import.meta.dir, ".generated-"));
  afterAll(async () => {
    server.stop();
    await rm(dir, { recursive: true, force: true });
  });

  await r.clientCreator({
    outputPath: dir,
    apiUrl: `${server.url}/graphql`,
    rumbleImportPath: join(import.meta.dir, "../../lib/ts/client/index.ts"),
  });

  const { client } = await import(join(dir, "client.ts"));
  const mine = data.posts
    .filter((p) => p.ownerId === me.id)
    .map((p) => p.id)
    .sort();

  test("queries with arguments", async () => {
    const posts = await client.query.posts({
      __args: { orderBy: { id: "asc" } },
      id: true,
      title: true,
    });

    expect(posts.map((p: any) => p.id)).toEqual(mine);

    const one = await client.query.post({
      __args: { id: mine[0] },
      id: true,
      title: true,
    });

    expect(one.title).toBeString();
  });

  test("values come back as they were sent, by the type of their field", async () => {
    const warn = spyOn(console, "warn");
    const day = new Date("2024-03-01");
    const at = new Date("2024-03-01T12:30:00.000Z");

    try {
      const echo = await client.query.echo({
        __args: { text: "2024-03-01", at, days: [[day]], big: 12n },
        text: true,
        at: true,
        days: true,
        big: true,
      });

      expect({ ...echo }).toEqual({
        text: "2024-03-01",
        at,
        days: [[day]],
        big: 12,
      });

      // the cache knows that `Echo` has no id
      expect(warn).not.toHaveBeenCalled();
    } finally {
      warn.mockRestore();
    }
  });

  test("a query's subscription twin updates after a mutation", async () => {
    const live = await client.subscribe.post({
      __args: { id: mine[0] },
      id: true,
      title: true,
    });

    expect(live.id).toBe(mine[0]);

    const seen: string[] = [];
    let wake = () => {};
    const stop = live.subscribe((p: any) => {
      if (p?.title) {
        seen.push(p.title);
      }

      wake();
    });

    // subscribed right after the await: the promise's subscription is joined, not a second one
    expect(r.activeSubscriptions()).toBe(1);

    await client.mutate.retitle({
      __args: { id: mine[0], title: "live!" },
      id: true,
      title: true,
    });

    const deadline = Date.now() + 5000;
    while (!seen.includes("live!") && Date.now() < deadline) {
      await new Promise<void>((done) => {
        wake = done;
        setTimeout(done, 100);
      });
    }

    expect(seen).toContain("live!");
    expect(live.title).toBe("live!");
    expect(r.activeSubscriptions()).toBe(1);
    stop();

    const ended = Date.now() + 3000;
    while (r.activeSubscriptions() > 0 && Date.now() < ended) {
      await new Promise((done) => setTimeout(done, 10));
    }

    expect(r.activeSubscriptions()).toBe(0);
  });
});
