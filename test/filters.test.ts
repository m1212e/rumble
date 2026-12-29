import { beforeEach, describe, expect, mock, test } from "bun:test";
import { eq } from "drizzle-orm";
import { parse } from "graphql";
import { makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";
import { makeRumbleSeedInstance } from "./rumble/baseInstance";

describe("test rumble abilities and filters", async () => {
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

  test("allow simple read with helper implementation and applied filters", async () => {
    rumble.abilities.users.allow(["read"]);
    rumble.abilities.users.filter(["read"]).by(({ entities }) => entities);

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
			query {
			  user(id: "${data.users[0].id}") {
				id
				firstName
			  }
			}
		  `),
    });

    expect(r).toEqual({
      data: {
        user: {
          id: data.users[0].id,
          firstName: data.users[0].firstName,
        },
      },
    });
  });

  test("filter out one on application level filters", async () => {
    rumble.abilities.users.allow(["read"]);

    rumble.abilities.users.filter("read").by(({ entities: _entities }) => {
      return [];
    });

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          user(id: "3e0bb3d0-2074-4a1e-6263-d13dd10cb0cf") {
            id
            firstName
          }
        }
      `),
    });

    expect((r as any).errors.length).toEqual(1);
  });

  test("filter out everything on application level filters", async () => {
    rumble.abilities.users.allow(["read"]);

    rumble.abilities.users.filter("read").by(({ entities: _entities }) => {
      return [];
    });

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
          }
        }
      `),
    });

    // all users should be readable
    expect((r as any).data.users.length).toEqual(0);
  });

  test("filter out some on application level filters", async () => {
    rumble.abilities.users.allow(["read"]);

    rumble.abilities.users.filter("read").by(({ entities }) => {
      return entities.slice(3);
    });

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
          }
        }
      `),
    });

    // all users should be readable
    expect((r as any).data.users.length).toEqual(197);
  });

  test("limits and counts include what application level filters drop", async () => {
    const hidden = new Set(data.users.slice(0, 150).map((u) => u.id));
    const page = data.users.map((u) => u.id).sort();
    const shown = (ids: string[]) => ids.filter((id) => !hidden.has(id));
    rumble.abilities.users.allow(["read"]);

    rumble.abilities.users
      .filter("read")
      .by(({ entities }) => entities.filter((u) => !hidden.has(u.id)));

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          usersCount
          users(orderBy: { id: asc }, limit: 100) {
            id
          }
          rest: users(orderBy: { id: asc }, limit: 100, offset: 100) {
            id
          }
        }
      `),
    });

    const { usersCount, users, rest } = (r as any).data;
    expect(usersCount).toBe(200);
    expect(users.map((u: any) => u.id)).toEqual(shown(page.slice(0, 100)));
    expect(rest.map((u: any) => u.id)).toEqual(shown(page.slice(100)));
  });

  test("filter out related on application level filters", async () => {
    rumble.abilities.users.allow(["read"]);
    rumble.abilities.posts.allow(["read"]);

    rumble.abilities.posts.filter("read").by(({ entities: _entities }) => {
      return [];
    });

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
            firstName
            posts {
              id
            }
          }
        }
      `),
    });

    // all users should be readable
    expect((r as any).data.users.length).toEqual(data.users.length);

    // no user should have any posts returned
    expect(
      (r as any).data.users.filter((u: any) => u.posts.length > 0).length,
    ).toEqual(0);
  });

  test("nullable one relation without a related row resolves to null", async () => {
    rumble.abilities.users.allow(["read"]);
    rumble.abilities.posts.allow(["read"]);
    rumble.abilities.users.filter("read").by(({ entities }) => entities);

    await db
      .update(schema.posts)
      .set({ ownerId: null })
      .where(eq(schema.posts.id, data.posts[0].id));

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          post(id: "${data.posts[0].id}") {
            id
            author {
              id
            }
          }
        }
      `),
    });

    expect((r as any).errors).toBeUndefined();

    expect((r as any).data.post).toEqual({
      id: data.posts[0].id,
      author: null,
    });
  });

  test("batches application level filter calls across sibling relations into a single invocation", async () => {
    rumble.abilities.users.allow(["read"]);
    rumble.abilities.posts.allow(["read"]);

    const filter = mock(({ entities }: { entities: any[] }) => entities);
    rumble.abilities.posts.filter("read").by(filter);

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
            posts {
              id
            }
          }
        }
      `),
    });

    expect((r as any).data.users.length).toEqual(data.users.length);

    // without batching this fires once per user, not once for the whole list
    expect(filter).toHaveBeenCalledTimes(1);
  });

  // TODO
  // test("filter out some related on application level filters with applied ability", async () => {
  //   rumble.abilities.users.allow(["read"]);
  //   // rumble.abilities.posts.allow(["read"]).when({
  //   //   where: {
  //   //     id: data.users[0].id,
  //   //   },
  //   // });
  //   rumble.abilities.posts.filter("read").by(({ entities }) => {
  //     return entities.slice(0, 3);
  //   });

  //   const { executor } = build();
  //   const r = await executor({
  //     document: parse(/* GraphQL */ `
  //       query {
  //         users {
  //           id
  //           firstName
  //           posts {
  //             id
  // 	  title
  // 	  text
  //           }
  //         }
  //       }
  //     `),
  //   });

  //   // all users should be readable
  //   expect((r as any).data.users.length).toEqual(data.users.length);
  //   // no user should have any posts returned
  //   expect(
  //     (r as any).data.users
  //       .map((u: any) => u.posts)
  //       .filter((u: any) => u.length > 0).length,
  //   ).toEqual(1);
  // });

  test("ensure presence of non requested fields on entity in filter", async () => {
    rumble.abilities.users.allow(["read"]);

    rumble.abilities.users.filter("read").by(({ entities }) => {
      for (const e of entities) {
        expect(e).toHaveProperty("email");
        expect(e).toHaveProperty("firstName");
        expect(e).toHaveProperty("lastName");
      }

      return [];
    });

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
          }
        }
      `),
    });

    // all users should be readable
    expect((r as any).data.users.length).toEqual(0);
  });

  test("filter out some on multiple application level filters", async () => {
    rumble.abilities.users.allow(["read"]);

    rumble.abilities.users.filter("read").by(({ entities }) => {
      return entities.slice(0, 10);
    });

    rumble.abilities.users.filter("read").by(({ entities }) => {
      return entities.slice(5, 20);
    });

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
          }
        }
      `),
    });

    // only the users both filters keep
    expect((r as any).data.users.length).toEqual(5);
  });

  test("filter out some on multiple application level filters with duplicates", async () => {
    rumble.abilities.users.allow(["read"]);

    const f1 = mock(({ entities }) => {
      return entities.slice(0, 10);
    });

    const f2 = mock(({ entities }) => {
      return entities.slice(0, 10);
    });

    rumble.abilities.users.filter("read").by(f1);
    rumble.abilities.users.filter("read").by(f2);

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
          }
        }
      `),
    });

    expect(f1).toHaveBeenCalled();
    expect(f2).toHaveBeenCalled();

    // all users should be readable
    expect((r as any).data.users.length).toEqual(10);
  });

  test("filter out with prefetch", async () => {
    rumble.abilities.users.allow(["read"]);

    let ctxRef: any;
    let prefetchResultRef: any;
    const filter = mock(async ({ entities, context, prefetched }) => {
      expect(ctxRef).toBe(context);
      expect(prefetchResultRef).toBe(prefetched);
      return entities.slice(0, 10);
    });

    const prefetch = mock(async ({ context }) => {
      ctxRef = context;
      prefetchResultRef = { some: "data" };
      return prefetchResultRef;
    });

    rumble.abilities.users.filter("read").prefetch(prefetch).by(filter);

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
          }
        }
      `),
    });

    expect(filter).toHaveBeenCalled();
    expect(prefetch).toHaveBeenCalled();

    // all users should be readable
    expect((r as any).data.users.length).toEqual(10);
  });

  test("filter function throw", async () => {
    rumble.abilities.users.allow(["read"]);

    const filter = mock(async () => {
      throw new Error("Filter error");
    });

    rumble.abilities.users.filter("read").by(filter);

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
          }
        }
      `),
    });

    expect(filter).toHaveBeenCalled();
    expect((r as any).errors.length).toEqual(1);
  });

  test("prefetch throw", async () => {
    rumble.abilities.users.allow(["read"]);

    const filter = mock(async () => {
      throw new Error("Filter error");
    });

    const prefetch = mock(async () => {
      throw new Error("Filter error");
    });

    rumble.abilities.users.filter("read").prefetch(prefetch).by(filter);

    const { executor } = build();
    const r = await executor({
      document: parse(/* GraphQL */ `
        query {
          users {
            id
          }
        }
      `),
    });

    expect(filter).toBeCalledTimes(0);
    expect(prefetch).toHaveBeenCalled();
    expect((r as any).errors.length).toEqual(1);
  });

  test("prefetch throw without entities to filter is not an unhandled rejection", async () => {
    rumble.abilities.users.allow(["read"]);
    rumble.abilities.posts.allow(["read"]);

    const prefetch = mock(async () => {
      throw new Error("Prefetch error");
    });

    rumble.abilities.users
      .filter("read")
      .prefetch(prefetch)
      .by(({ entities }) => entities);

    await db
      .update(schema.posts)
      .set({ ownerId: null })
      .where(eq(schema.posts.id, data.posts[0].id));

    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", onUnhandled);

    try {
      const { executor } = build();
      const r = await executor({
        document: parse(/* GraphQL */ `
          query {
            post(id: "${data.posts[0].id}") {
              author {
                id
              }
            }
          }
        `),
      });

      // give a dangling rejection the chance to surface
      await new Promise((resolve) => setTimeout(resolve, 10));

      expect(prefetch).toHaveBeenCalled();
      expect((r as any).data.post.author).toBeNull();
      expect(unhandled).toEqual([]);
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }
  });

  test("nested prefetching", async () => {
    rumble.abilities.users.allow(["read"]);

    const prefetch = mock(async () => {
      return {};
    });

    rumble.abilities.users
      .filter(["read"])
      .prefetch(prefetch)
      .by(({ entities }) => entities);

    rumble.abilities.posts
      .filter(["read"])
      .prefetch(prefetch)
      .by(({ entities }) => entities);

    const { executor } = build();
    await executor({
      document: parse(/* GraphQL */ `
			query {
			  user(id: "${data.users[0].id}") {
				id
				firstName
				posts {
				  id
				}
			  }
			}
		  `),
    });

    expect(prefetch).toBeCalledTimes(2);
  });

  // Regression coverage for tables that are `.allow(...)`ed with no `.when()`
  // at all (i.e. fully unrestricted at the DB level) and rely entirely on an
  // application-level (`.filter().by()`) runtime filter — a common setup for
  // apps that delegate row-level authorization to an external system (e.g.
  // SpiceDB) instead of expressing it as a drizzle `where`. This is also the
  // shape that produced the "Unexpected 'undefined' in filter value" crash
  // in some drizzle-orm versions before EmptyFilter handling was added.
  describe("unrestricted ability + application-level filter only", () => {
    test("three levels of nested relations resolve without a query-building error", async () => {
      rumble.abilities.users.allow(["read"]);
      rumble.abilities.posts.allow(["read"]);
      rumble.abilities.comments.allow(["read"]);

      rumble.abilities.users.filter("read").by(({ entities }) => entities);
      rumble.abilities.posts.filter("read").by(({ entities }) => entities);

      rumble.abilities.comments.filter("read").by(({ entities }) => entities);

      const { executor } = build();
      const r = await executor({
        document: parse(/* GraphQL */ `
          query {
            users {
              id
              posts {
                id
                comments {
                  id
                }
              }
            }
          }
        `),
      });

      expect((r as any).errors).toBeUndefined();
      expect((r as any).data.users.length).toEqual(data.users.length);
    });

    test("mutation returning nested relations resolves without a query-building error", async () => {
      rumble.abilities.users.allow(["read", "update"]);
      rumble.abilities.posts.allow(["read"]);
      rumble.abilities.comments.allow(["read"]);

      rumble.abilities.users.filter("read").by(({ entities }) => entities);
      rumble.abilities.posts.filter("read").by(({ entities }) => entities);

      rumble.abilities.comments.filter("read").by(({ entities }) => entities);

      const { executor } = build();
      const r = await executor({
        document: parse(/* GraphQL */ `
          mutation {
            updateUsername(userId: "${data.users[0].id}", firstName: "Changed") {
              id
              firstName
              posts {
                id
                comments {
                  id
                }
              }
            }
          }
        `),
      });

      expect((r as any).errors).toBeUndefined();
      expect((r as any).data.updateUsername.firstName).toEqual("Changed");
    });
  });
});
