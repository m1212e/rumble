import { describe, expect, test } from "bun:test";
import { rumble } from "../src";
import { makeSeededDBInstanceForTest } from "./db/db";

describe("writes through abilities", async () => {
  const setup = async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const me = data.users[0]!;
    const r = await rumble({ db, context: () => ({ userId: me.id }) });
    r.abilityBuilder.users.allow("read");
    r.abilityBuilder.posts
      .allow("read")
      .when({ columns: ["id", "title", "ownerId"] });
    // only posts of your own, and not their text
    r.abilityBuilder.posts.allow("create").when(({ userId }) => ({
      where: (p) => p.ownerId.eq(userId),
      columns: ["id", "title", "ownerId"],
    }));
    r.abilityBuilder.posts
      .allow("delete")
      .when(({ userId }) => ({ where: (p) => p.ownerId.eq(userId) }));
    r.implementObject({ table: "posts", refName: "Post" });
    r.implementObject({ table: "users", refName: "User" });
    r.implementQuery({ table: "posts" });
    r.mutationField("createPost", {
      type: "String",
      args: { owner: "String!", text: "String" },
      resolve: async (_root, args, _ctx, { db: tools }) => {
        const values: Record<string, unknown> = {
          id: crypto.randomUUID(),
          title: "new",
          ownerId: args.owner,
        };
        if (args.text) values.text = args.text;
        const post = await tools.posts.insert(values as any);
        return JSON.stringify(post);
      },
    });
    r.mutationField("deletePosts", {
      type: "Int!",
      args: { owner: "String!" },
      resolve: async (_root, args, _ctx, { db: tools }) =>
        (await tools.posts.delete({ where: (p) => p.ownerId.eq(args.owner) }))
          .length,
    });
    const run = (query: string) =>
      r.execute({ query }, { userId: me.id }) as Promise<any>;
    return { run, me, data, db };
  };

  test("inserts a row the caller may create, returning what it may read", async () => {
    const { run, me } = await setup();
    const res = await run(`mutation { createPost(owner: "${me.id}") }`);
    expect(res.errors).toBeUndefined();
    const post = JSON.parse(res.data.createPost);
    expect(post).toMatchObject({ title: "new", ownerId: me.id });
    expect(post).not.toHaveProperty("text");
  });

  test("rejects a row outside the condition and leaves nothing behind", async () => {
    const { run, data, db } = await setup();
    const other = data.users[1]!;
    const before = await db.$count((await import("./db/schema")).posts);
    const res = await run(`mutation { createPost(owner: "${other.id}") }`);
    expect(res.errors[0].message).toMatch(/Not allowed to create/);
    expect(await db.$count((await import("./db/schema")).posts)).toBe(before);
  });

  test("rejects a column the action does not grant", async () => {
    const { run, me } = await setup();
    const res = await run(
      `mutation { createPost(owner: "${me.id}", text: "hi") }`,
    );
    expect(res.errors[0].message).toMatch(/Not allowed to set `text`/);
  });

  test("deletes only rows the caller may delete", async () => {
    const { run, me, data } = await setup();
    const mine = data.posts.filter((p) => p.ownerId === me.id).length;
    const other = data.users.find((u) =>
      data.posts.some((p) => p.ownerId === u.id && u.id !== me.id),
    )!;
    expect(
      (await run(`mutation { deletePosts(owner: "${other.id}") }`)).data
        .deletePosts,
    ).toBe(0);
    expect(
      (await run(`mutation { deletePosts(owner: "${me.id}") }`)).data
        .deletePosts,
    ).toBe(mine);
  });
});
