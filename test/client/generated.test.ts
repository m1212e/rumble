// The generated client against a real server on the engine.
import { afterAll, describe, expect, test } from "bun:test";
import { mkdtemp, rm } from "node:fs/promises";
import { join } from "node:path";
import { rumble } from "../../lib/ts";
import { makeSeededDBInstanceForTest } from "../db/db";

process.env.NODE_ENV ??= "development";

describe("generated client", async () => {
  const { db, data } = await makeSeededDBInstanceForTest();
  const me = data.users[0]!;
  const r = await rumble({
    db,
    context: () => ({ userId: me.id }),
    subscriptionDebounceMs: 0,
  });
  r.abilityBuilder.users.allow("read");
  r.abilityBuilder.posts
    .allow(["read", "update"])
    .when(({ userId }) => ({ where: (p) => p.ownerId.eq(userId) }));
  const Post = r.implementObject({ table: "posts" });
  r.implementObject({ table: "users" });
  r.implementQuery({ table: "posts" });
  r.implementQuery({ table: "users" });
  r.mutationField("retitle", {
    type: Post,
    args: { id: "ID!", title: "String!" },
    resolve: async (_root, args, _ctx, { db: tools }) =>
      (
        await tools.posts.update({
          where: (p) => p.id.eq(args.id),
          set: { title: args.title },
        })
      )[0],
  });
  const server = Bun.serve({ port: 0, fetch: r.handle });
  // inside the package, so the generated code finds its dependencies
  const dir = await mkdtemp(join(import.meta.dir, ".generated-"));
  afterAll(async () => {
    server.stop(true);
    await rm(dir, { recursive: true, force: true });
  });
  await r.clientCreator({
    outputPath: dir,
    apiUrl: `http://localhost:${server.port}/graphql`,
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

  test("a query's subscription twin updates after a mutation", async () => {
    const live = await client.subscribe.post({
      __args: { id: mine[0] },
      id: true,
      title: true,
    });
    const seen: string[] = [];
    const stop = live.subscribe((p: any) => p?.title && seen.push(p.title));
    await new Promise((done) => setTimeout(done, 200));
    await client.mutate.retitle({
      __args: { id: mine[0], title: "live!" },
      id: true,
      title: true,
    });
    for (let i = 0; i < 50 && !seen.includes("live!"); i++)
      await new Promise((done) => setTimeout(done, 50));
    stop();
    expect(seen).toContain("live!");
  });
});
