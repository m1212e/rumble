import { beforeEach, describe, expect, test } from "bun:test";
import { eq } from "drizzle-orm";
import { parse } from "graphql";
import { makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";
import { makeRumbleSeedInstance } from "./rumble/baseInstance";

/**
 * Ported from `resolveRules.test.ts`, `statementSize.test.ts` and
 * `sqlWhereRelations.test.ts`. The TS library resolved relational rules to
 * primary key lists to keep drizzle's statements small. The engine loads one
 * query per relation level, so a relational rule appears once per statement
 * and is evaluated by the database at query time: the setting is gone, and
 * these tests check that the results stay the same.
 */
describe("relational rules", async () => {
  let { db, data } = await makeSeededDBInstanceForTest();

  beforeEach(async () => {
    const s = await makeSeededDBInstanceForTest();
    db = s.db;
    data = s.data;
  });

  const post = () => data.posts[0]!;
  const owner = () => data.users.find((u) => u.id === post().ownerId)!;
  const ids = (r: any) => r.data.users.map((u: any) => u.id).sort();

  test("a relational rule reads the rows it matches", async () => {
    const { rumble, build } = await makeRumbleSeedInstance(db, owner().id);
    rumble.abilityBuilder.users.allow("read").when({
      where: (u) => u.posts.some((p) => p.id.eq(post().id)),
    });

    const r: any = await build().executor({
      document: parse("{ users { id } }"),
    });

    expect(r.errors).toBeUndefined();
    expect(ids(r)).toEqual([owner().id]);
  });

  test("a rule matching no row grants nothing", async () => {
    const { rumble, build } = await makeRumbleSeedInstance(db, owner().id);
    rumble.abilityBuilder.users.allow("read").when({
      where: (u) => u.posts.some((p) => p.id.eq("no such post")),
    });

    const r: any = await build().executor({
      document: parse("{ users { id } }"),
    });

    expect(r.errors).toBeUndefined();
    expect(r.data.users).toEqual([]);
  });

  test("relational and plain rules combine", async () => {
    const { rumble, build } = await makeRumbleSeedInstance(db, owner().id);
    const other = data.users.find((u) => u.id !== owner().id)!;
    rumble.abilityBuilder.users
      .allow("read")
      .when(() => ({ where: (u) => u.id.eq(other.id) }));

    rumble.abilityBuilder.users.allow("read").when({
      where: (u) => u.posts.some((p) => p.id.eq(post().id)),
    });

    const r: any = await build().executor({
      document: parse("{ users { id } }"),
    });

    expect(r.errors).toBeUndefined();
    expect(ids(r)).toEqual([owner().id, other.id].sort());
  });

  test("filters nested three relations deep match a plain join", async () => {
    const { rumble, build } = await makeRumbleSeedInstance(db, owner().id);
    const commenter = data.comments[0]!.ownerId;
    // users with a post that has a comment by the commenter
    rumble.abilityBuilder.users.allow("read").when({
      where: (u) =>
        u.posts.some((p) => p.comments.some((c) => c.author.id.eq(commenter))),
    });

    const r: any = await build().executor({
      document: parse("{ users { id } }"),
    });

    expect(r.errors).toBeUndefined();

    const postIds = new Set(
      data.comments.filter((c) => c.ownerId === commenter).map((c) => c.postId),
    );

    const expected = [
      ...new Set(
        data.posts.filter((p) => postIds.has(p.id)).map((p) => p.ownerId),
      ),
    ].sort();

    expect(expected.length).toBeGreaterThan(0);
    expect(ids(r)).toEqual(expected);
  });

  test("nested selections apply relational rules on every level", async () => {
    const { rumble, build } = await makeRumbleSeedInstance(db, owner().id);
    rumble.abilityBuilder.users.allow("read");

    rumble.abilityBuilder.posts.allow("read").when({
      where: (p) => p.author.id.eq(owner().id),
    });

    const r: any = await build().executor({
      document: parse("{ users { id posts { id author { posts { id } } } } }"),
    });

    expect(r.errors).toBeUndefined();

    const own = data.posts
      .filter((p) => p.ownerId === owner().id)
      .map((p) => p.id)
      .sort();

    for (const u of r.data.users) {
      const got = u.posts.map((p: any) => p.id).sort();
      expect(got).toEqual(u.id === owner().id ? own : []);

      for (const p of u.posts) {
        expect(p.author.posts.map((x: any) => x.id).sort()).toEqual(own);
      }
    }
  });

  test("every root field sees the current data, mutations included", async () => {
    const { rumble, build } = await makeRumbleSeedInstance(db, owner().id);
    const marker = `marked-${Math.random()}`;
    // readable: the owners of posts titled with the marker
    rumble.abilityBuilder.users.allow("read").when({
      where: (u) => u.posts.some((p) => p.title.eq(marker)),
    });

    rumble.abilityBuilder.posts.allow("read");

    const UserRef = { table: "users", name: "User" } as const;
    const newOwner = data.users[5]!;
    rumble.mutationField("markPost", {
      type: "Boolean",
      // reads the user rules (nobody matches yet), then marks a post
      resolve: async ({ guarded: rdb }) => {
        expect(await rdb.users.findMany({})).toEqual([]);

        await db
          .update(schema.posts)
          .set({ title: marker })
          .where(eq(schema.posts.id, post().id));

        await db
          .update(schema.posts)
          .set({ ownerId: newOwner.id })
          .where(eq(schema.posts.id, post().id));

        return true;
      },
    });

    rumble.mutationField("readableUsers", {
      type: [UserRef as any],
      resolve: ({ guarded: rdb }) => rdb.users.findMany({}),
    });

    const r: any = await build().executor({
      document: parse("mutation { markPost readableUsers { id } }"),
    });

    expect(r.errors).toBeUndefined();
    expect(r.data.readableUsers).toEqual([{ id: newOwner.id }]);
  });
});
