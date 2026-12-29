import { beforeEach, describe, expect, test } from "bun:test";
import { eq } from "drizzle-orm";
import { parse, print } from "graphql";
import { rumble as makeRumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";
import { makeRumbleSeedInstance } from "./rumble/baseInstance";

describe("per row column abilities", async () => {
  let { db, data } = await makeSeededDBInstanceForTest();
  let { rumble, build } = await makeRumbleSeedInstance(
    db,
    data.users.at(0)?.id,
  );

  beforeEach(async () => {
    const s = await makeSeededDBInstanceForTest();
    db = s.db;
    data = s.data;

    const r = await makeRumbleSeedInstance(db, data.users.at(0)?.id);
    rumble = r.rumble;
    build = r.build;
  });

  // full own row, everyone else without email
  const registerSelfAndOthers = () => {
    rumble.abilities.users
      .allow("read")
      .when(({ context: { userId }, fields: u }) => ({
        where: u.id.eq(userId),
      }));

    rumble.abilities.users.allow("read").when({
      columns: { id: true, firstName: true, lastName: true },
    });
  };

  test("non null masked column errors on foreign rows only", async () => {
    registerSelfAndOthers();

    const { executor } = build();
    const r: any = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
            email
          }
        }
      `),
    });

    expect(r.data).toBeNull();
    expect(r.errors.length).toBeGreaterThan(0);

    for (const error of r.errors) {
      expect(error.path.at(-1)).toEqual("email");
    }
  });

  test("nullable masked column resolves to null on foreign rows", async () => {
    rumble.abilities.users
      .allow("read")
      .when(({ context: { userId }, fields: u }) => ({
        where: u.id.eq(userId),
      }));

    rumble.abilities.users.allow("read").when({
      columns: { id: true, firstName: true, email: true },
    });

    const { executor } = build();
    const r: any = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
            lastName
          }
        }
      `),
    });

    expect(r.errors).toBeUndefined();

    const self = data.users[0];
    for (const u of r.data.users) {
      if (u.id === self.id) {
        expect(u.lastName).toEqual(self.lastName);
      } else {
        expect(u.lastName).toBeNull();
      }
    }
  });

  test("single query on own row returns the restricted column", async () => {
    registerSelfAndOthers();

    const { executor } = build();
    const self = data.users[0];
    const r: any = await executor({
      document: parse(/* GraphQL */ `
        query {
          user(id: "${self.id}") {
            id
            email
          }
        }
      `),
    });

    expect(r).toEqual({ data: { user: { id: self.id, email: self.email } } });
  });

  test("single query on foreign row masks the restricted column", async () => {
    registerSelfAndOthers();

    const { executor } = build();
    const other = data.users[1];
    const r: any = await executor({
      document: parse(/* GraphQL */ `
        query {
          user(id: "${other.id}") {
            id
            email
          }
        }
      `),
    });

    expect(r.errors.length).toEqual(1);
    expect(r.errors[0].path).toEqual(["user", "email"]);
  });

  test("relations mask per row as well", async () => {
    rumble.abilities.users
      .allow("read")
      .when(({ context: { userId }, fields: u }) => ({
        where: u.id.eq(userId),
      }));

    rumble.abilities.users.allow("read").when({
      columns: { id: true, firstName: true, email: true },
    });

    rumble.abilities.posts.allow("read");

    const { executor } = build();
    const r: any = await executor({
      document: parse(/* GraphQL */ `
        query {
          posts {
            id
            author {
              id
              lastName
            }
          }
        }
      `),
    });

    expect(r.errors).toBeUndefined();

    const self = data.users[0];
    let sawSelf = false;
    let sawOther = false;
    for (const p of r.data.posts) {
      if (!p.author) {
        continue;
      }

      if (p.author.id === self.id) {
        sawSelf = true;
        expect(p.author.lastName).toEqual(self.lastName);
      } else {
        sawOther = true;
        expect(p.author.lastName).toBeNull();
      }
    }

    expect(sawOther).toBeTrue();

    if (!sawSelf) {
      expect(data.posts.some((p: any) => p.ownerId === self.id)).toBeFalse();
    }
  });

  test("explicit columns on both abilities with a real where on the broader one", async () => {
    const self = data.users[0];
    rumble.abilities.users
      .allow("read")
      .when(({ context: { userId }, fields: u }) => ({
        where: u.id.eq(userId),
        columns: { id: true, firstName: true, lastName: true, email: true },
      }));

    rumble.abilities.users.allow("read").when({
      where: (u) => u.posts.some(),
      columns: { id: true, firstName: true },
    });

    const { executor } = build();
    const r: any = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
            firstName
            lastName
          }
        }
      `),
    });

    expect(r.errors).toBeUndefined();

    const owners = new Set(data.posts.map((p: any) => p.ownerId));
    const expectedIds = new Set([self.id, ...owners]);
    expect(new Set(r.data.users.map((u: any) => u.id))).toEqual(expectedIds);

    for (const u of r.data.users) {
      const original = data.users.find((d: any) => d.id === u.id)!;
      expect(u.firstName).toEqual(original.firstName);
      expect(u.lastName).toEqual(u.id === self.id ? original.lastName : null);
    }
  });

  test("relational where filters are evaluated on nested relation rows", async () => {
    const commentedPost = data.posts.find((p: any) =>
      data.comments.some((c: any) => c.postId === p.id),
    )!;

    const self = data.users.find((u: any) => u.id === commentedPost.ownerId)!;
    ({ rumble, build } = await makeRumbleSeedInstance(db, self.id));

    rumble.abilities.users
      .allow("read")
      .when(({ context: { userId }, fields: u }) => ({
        where: u.comments.some((c) => c.post.ownerId.eq(userId)),
      }));

    rumble.abilities.users.allow("read").when({
      columns: { id: true, firstName: true, email: true },
    });

    rumble.abilities.comments.allow("read");

    const commenters = new Set(
      data.comments
        .filter((c: any) =>
          data.posts.some(
            (p: any) => p.id === c.postId && p.ownerId === self.id,
          ),
        )
        .map((c: any) => c.ownerId),
    );

    const { executor } = build();
    const r: any = await executor({
      document: parse(/* GraphQL */ `
        query {
          comments {
            id
            author {
              id
              lastName
            }
          }
        }
      `),
    });

    expect(r.errors).toBeUndefined();

    let sawVisible = false;
    let sawMasked = false;
    for (const c of r.data.comments) {
      const original = data.users.find((d: any) => d.id === c.author.id)!;
      if (commenters.has(c.author.id)) {
        sawVisible = true;
        expect(c.author.lastName).toEqual(original.lastName);
      } else {
        sawMasked = true;
        expect(c.author.lastName).toBeNull();
      }
    }

    expect(sawMasked).toBeTrue();
    expect(sawVisible).toBeTrue();
  });

  test("column restrictions of a single ability apply to relations", async () => {
    rumble.abilities.users.allow("read").when({
      columns: { id: true, firstName: true, email: true },
    });

    rumble.abilities.posts.allow("read");

    const { executor } = build();
    const r: any = await executor({
      document: parse(/* GraphQL */ `
        query {
          posts {
            author {
              id
              lastName
              fullName
            }
          }
        }
      `),
    });

    expect(r.errors).toBeUndefined();

    for (const p of r.data.posts) {
      expect(p.author.lastName).toBeNull();

      expect(p.author.fullName).toEqual(
        `${
          data.users.find((d: any) => d.id === p.author.id)!.firstName
        } undefined`,
      );
    }
  });

  test("custom resolvers using the read filter are masked per row", async () => {
    registerSelfAndOthers();
    rumble.abilities.users.allow("update");

    const { executor } = build();
    const [self, other] = data.users;

    const own: any = await executor({
      document: parse(/* GraphQL */ `
        mutation {
          updateUsername(userId: "${self.id}", firstName: "a") {
            id
            email
          }
        }
      `),
    });

    expect(own.errors).toBeUndefined();
    expect(own.data.updateUsername.email).toEqual(self.email);

    const foreign: any = await executor({
      document: parse(/* GraphQL */ `
        mutation {
          updateUsername(userId: "${other.id}", firstName: "b") {
            id
            email
          }
        }
      `),
    });

    expect(foreign.errors.length).toEqual(1);
    expect(foreign.errors[0].path).toEqual(["updateUsername", "email"]);
  });

  test("list resolvers returning promises are masked per row", async () => {
    registerSelfAndOthers();

    rumble.queryField("usersByIds", {
      type: [{ table: "users", name: "User" }],
      args: { ids: ["String"] },
      // rows (or their ids) come back through the caller's read abilities
      resolve: ({ args }) => args.ids,
    });

    const { executor } = build();
    const [self, other] = data.users;

    const r: any = await executor({
      document: parse(/* GraphQL */ `
        query {
          usersByIds(ids: ["${self.id}", "${other.id}"]) {
            id
            email
          }
        }
      `),
    });

    expect(r.errors?.length).toEqual(1);
    expect(r.errors[0].path).toEqual(["usersByIds", 1, "email"]);
  });

  test("runtime filters see the rows before they are masked", async () => {
    registerSelfAndOthers();
    rumble.abilities.posts.allow("read");

    const seenEmails: unknown[] = [];
    rumble.abilities.users.filter("read").by(({ entities }) => {
      seenEmails.push(...entities.map((e) => e.email));
      return entities;
    });

    const { executor } = build();
    const r: any = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
            firstName
          }
          posts(limit: 5) {
            author {
              id
              firstName
            }
          }
        }
      `),
    });

    expect(r.errors).toBeUndefined();
    expect(seenEmails.length).toBeGreaterThan(5);

    for (const email of seenEmails) {
      expect(typeof email).toEqual("string");
    }
  });

  describe("rows pothos reloads on its own", () => {
    // returns the row without query(), so pothos reloads it
    const registerDirectUpdate = () => {
      rumble.abilities.users.allow("update");

      rumble.mutationField("renameDirect", {
        type: { table: "users", name: "User" },
        args: { id: "String", firstName: "String" },
        // writes with drizzle directly; rumble reloads the row it returns
        resolve: async ({ args }) => {
          const [row] = await db
            .update(schema.users)
            .set({ firstName: args.firstName })
            .where(eq(schema.users.id, args.id))
            .returning();

          return row!;
        },
      });
    };

    const rename = (executor: any, id: string, selection: string) =>
      executor({
        document: parse(/* GraphQL */ `
          mutation {
            renameDirect(id: "${id}", firstName: "renamed") {
              ${selection}
            }
          }
        `),
      });

    test("applies the column abilities of the reloaded row", async () => {
      registerSelfAndOthers();
      registerDirectUpdate();

      const { executor } = build();
      const [self, other] = data.users;

      const own: any = await rename(executor, self.id, "id firstName email");
      expect(own.errors).toBeUndefined();

      expect(own.data.renameDirect).toEqual({
        id: self.id,
        firstName: "renamed",
        email: self.email,
      });

      const foreign: any = await rename(executor, other.id, "id email");
      expect(foreign.errors.length).toEqual(1);
      expect(foreign.errors[0].path).toEqual(["renameDirect", "email"]);
    });

    test("matches reloaded rows whose primary key is masked", async () => {
      rumble.abilities.users
        .allow("read")
        .when(({ context: { userId }, fields: u }) => ({
          where: u.id.eq(userId),
        }));

      // foreign rows don't get the id
      rumble.abilities.users.allow("read").when({
        columns: { firstName: true },
      });

      registerDirectUpdate();

      const { executor } = build();
      const other = data.users[1];

      // lastName isn't on the returned row's selection, so pothos reloads it
      const foreign: any = await rename(
        executor,
        other.id,
        "firstName lastName",
      );

      expect(foreign.errors).toBeUndefined();

      expect(foreign.data.renameDirect).toEqual({
        firstName: "renamed",
        lastName: null,
      });

      // the masked id stays hidden from the client
      const withId: any = await rename(executor, other.id, "id firstName");
      expect(withId.errors.length).toEqual(1);
      expect(withId.errors[0].path).toEqual(["renameDirect", "id"]);
    });

    test("rows reload by a primary key no ability grants", async () => {
      rumble.abilities.users.allow("read").when({
        columns: { firstName: true },
      });

      rumble.abilities.posts.allow("read");

      const { executor } = build();

      // the same relation with differing args makes pothos reload the users
      const reloaded: any = await executor({
        document: parse(/* GraphQL */ `
          query {
            users(limit: 3) {
              firstName
              a: posts(limit: 1) {
                id
              }
              b: posts(limit: 2) {
                id
              }
            }
          }
        `),
      });

      expect(reloaded.errors).toBeUndefined();
      expect(reloaded.data.users.length).toEqual(3);

      const withId: any = await executor({
        document: parse(/* GraphQL */ `
          query {
            users(limit: 3) {
              id
            }
          }
        `),
      });

      expect(withId.data).toBeNull();
      expect(withId.errors.length).toBeGreaterThan(0);

      for (const error of withId.errors) {
        expect(error.path.at(-1)).toEqual("id");
      }
    });

    test("reloads of rows listed with a custom listAction use that action", async () => {
      const r = await makeRumble({
        db,
        actions: ["read", "list"],
        context: () => ({ userId: data.users[0].id }),
      });

      r.implementObject({ refName: "User", table: "users" });
      r.implementObject({ refName: "Post", table: "posts" });
      r.implementObject({ refName: "Comment", table: "comments" });
      r.implementQuery({ table: "users", listAction: "list" });
      r.abilities.posts.allow("read");

      let readAbilityUsed = false;
      r.abilities.users.allow("list");

      // grants nothing, only records that the read action was evaluated
      r.abilities.users.allow("read").when(() => {
        readAbilityUsed = true;
        return undefined;
      });

      const executor = ({ document }: any) =>
        r.execute({ query: print(document) }, { userId: data.users[0].id });

      // the same relation with differing args can't be merged into the
      // list query, so pothos reloads the user rows to resolve the second one
      const result: any = await executor({
        document: parse(/* GraphQL */ `
          query {
            users(limit: 3) {
              id
              a: posts(limit: 1) {
                id
              }
              b: posts(limit: 2) {
                id
              }
            }
          }
        `),
      });

      expect(result.errors).toBeUndefined();
      expect(result.data.users.length).toEqual(3);
      expect(readAbilityUsed).toBeFalse();
    });

    test("does not find rows the requester may not read", async () => {
      rumble.abilities.users
        .allow("read")
        .when(({ context: { userId }, fields: u }) => ({
          where: u.id.eq(userId),
        }));

      registerDirectUpdate();

      const { executor } = build();
      const [self, other] = data.users;

      const own: any = await rename(executor, self.id, "id firstName");
      expect(own.errors).toBeUndefined();
      expect(own.data.renameDirect.firstName).toEqual("renamed");

      const foreign: any = await rename(executor, other.id, "id firstName");
      expect(foreign.data).toBeNull();
      // the row is not readable, so the non-null field itself fails
      expect(foreign.errors[0].path).toEqual(["renameDirect"]);
    });
  });
});
