// Drizzle relations `through` a third table, as many-to-many ones are.
import { describe, expect, test } from "bun:test";
import { defineRelations, eq } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const users = pg.pgTable("users", { id: pg.text().primaryKey() });

const posts = pg.pgTable("posts", {
  id: pg.text().primaryKey(),
  authorId: pg.text("author_id").notNull(),
  hidden: pg.boolean().notNull(),
});

const likes = pg.pgTable(
  "likes",
  { userId: pg.text("user_id"), postId: pg.text("post_id") },
  (t) => [pg.primaryKey({ columns: [t.userId, t.postId] })],
);

const comments = pg.pgTable("comments", {
  id: pg.text().primaryKey(),
  postId: pg.text("post_id").notNull(),
});

const relations = defineRelations({ users, posts, likes, comments }, (r) => ({
  users: {
    liked: r.many.posts({
      from: r.users.id.through(r.likes.userId),
      to: r.posts.id.through(r.likes.postId),
      alias: "likes",
    }),
    visibleLiked: r.many.posts({
      from: r.users.id.through(r.likes.userId),
      to: r.posts.id.through(r.likes.postId),
      where: { hidden: false },
    }),
    // over a table with rows of its own, and not to its key
    received: r.many.comments({
      from: r.users.id.through(r.posts.authorId),
      to: r.comments.postId.through(r.posts.id),
    }),
  },
  // `from` and `to` are those of `liked`
  posts: { likedBy: r.many.users({ alias: "likes" }) },
  comments: {
    postAuthor: r.one.users({
      from: r.comments.postId.through(r.posts.id),
      to: r.users.id.through(r.posts.authorId),
      optional: false,
    }),
  },
}));

async function setup({
  ruled = false,
  readLikes = (likes: any) => likes.allow("read"),
} = {}) {
  const db = await makeDBForTest(
    `create table users (id text primary key);
     create table posts (id text primary key, author_id text not null, hidden boolean not null);
     create table likes (user_id text, post_id text, primary key (user_id, post_id));
     create table comments (id text primary key, post_id text not null);
     insert into users values ('ada'), ('bob'), ('cleo');
     insert into posts values ('a1', 'ada', false), ('a2', 'ada', true), ('b1', 'bob', false);
     insert into likes values ('ada', 'b1'), ('bob', 'a1'), ('bob', 'a2'), ('bob', 'b1');
     insert into comments values ('c1', 'a1'), ('c2', 'a1'), ('c3', 'b1');`,
    relations,
  );

  // the documents nest three lists
  const r = await rumble({ db, limits: { maxRows: null } });
  r.abilities.users.allow("read");
  r.abilities.comments.allow("read");
  readLikes(r.abilities.likes);
  if (ruled) {
    r.abilities.posts.allow("read").when({ where: { likedBy: { id: "ada" } } });
  } else {
    r.abilities.posts.allow("read");
  }

  // `likes` is not in the API
  const User = r.implementObject({ table: "users" });
  r.implementObject({ table: "posts" });
  r.implementObject({ table: "comments" });
  r.implementQuery({ table: "users" });
  r.implementQuery({ table: "posts" });
  r.implementQuery({ table: "comments" });

  r.queryField("resolvedUsers", {
    type: [User],
    resolve: ({ guarded }) => guarded.users.findMany(),
  });

  r.queryField("likers", {
    type: ["String"],
    args: { post: "ID" },
    resolve: async ({ args, guarded }) => {
      const rows = await guarded.users.findMany({
        where: { liked: { id: args.post } },
      });

      return rows.map((row) => row.id).sort();
    },
  });

  r.queryField("sqlPosts", {
    type: ["String"],
    resolve: async ({ guarded }) => {
      const canRead = await guarded.posts.sql("read");
      const rows = await db.select().from(posts).where(canRead());
      return rows.map((row) => row.id).sort();
    },
  });

  const run = async (query: string) => {
    const { data, errors } = await r.execute({ query }, {});
    expect(errors).toBeUndefined();
    return data;
  };

  return { db, r, run };
}

const idsOf = (rows: any[], field: string) =>
  Object.fromEntries(
    rows.map((row) => [row.id, row[field].map((r: any) => r.id).sort()]),
  );

describe("relations through a third table", async () => {
  test("keep their order and pages next to a filter in code", async () => {
    const { run } = await setup({
      readLikes: (likes) => {
        likes.allow("read");
        likes.filter("read").by(({ entities }: any) => entities);
      },
    });

    const liked = async (args: string) =>
      (await run(`{ user(id: "bob") { liked(${args}) { id } } }`)).user.liked;

    const descending = "orderBy: { id: desc }";
    expect(await liked(descending)).toEqual([
      { id: "b1" },
      { id: "a2" },
      { id: "a1" },
    ]);
    expect(await liked(`${descending}, limit: 1`)).toEqual([{ id: "b1" }]);
  });

  const { db, r, run } = await setup();

  // `users` is read with one statement, `resolvedUsers` after the resolver
  test.each(["users", "resolvedUsers"])("list the rows (%s)", async (root) => {
    const data = await run(
      `{ rows: ${root} { id liked { id likedBy { id } } visibleLiked { id } received { id } } }`,
    );

    expect(idsOf(data.rows, "liked")).toEqual({
      ada: ["b1"],
      bob: ["a1", "a2", "b1"],
      cleo: [],
    });

    expect(idsOf(data.rows, "visibleLiked")).toEqual({
      ada: ["b1"],
      bob: ["a1", "b1"],
      cleo: [],
    });

    expect(idsOf(data.rows, "received")).toEqual({
      ada: ["c1", "c2"],
      bob: ["c3"],
      cleo: [],
    });

    const [{ liked }] = data.rows.filter((row: any) => row.id === "ada");
    expect(idsOf(liked, "likedBy")).toEqual({ b1: ["ada", "bob"] });
  });

  test("give what drizzle gives, sorted and paged", async () => {
    const data = await run(
      "{ users(orderBy: { id: asc }) { id liked(orderBy: { id: desc }, limit: 2, offset: 1) { id } } }",
    );

    const columns = { id: true } as const;
    expect(data.users).toEqual(
      await db.query.users.findMany({
        columns,
        orderBy: { id: "asc" },
        with: {
          liked: { columns, orderBy: { id: "desc" }, limit: 2, offset: 1 },
        },
      }),
    );
  });

  test("lead to one row", async () => {
    const data = await run(
      "{ comments(orderBy: { id: asc }) { id postAuthor { id } } }",
    );

    expect(data.comments.map((c: any) => c.postAuthor.id)).toEqual([
      "ada",
      "ada",
      "bob",
    ]);
  });

  test("clients and code filter by them", async () => {
    const data = await run(
      `{ users(where: { liked: { hidden: { eq: true } } }) { id }
         none: users(where: { NOT: { liked: {} } }) { id }
         comments(where: { postAuthor: { id: { eq: "bob" } } }) { id }
         likers(post: "b1") }`,
    );

    expect(data).toEqual({
      users: [{ id: "bob" }],
      none: [{ id: "cleo" }],
      comments: [{ id: "c3" }],
      likers: ["ada", "bob"],
    });
  });

  test("both of their tables count as joins of a filter", async () => {
    const liked = Array.from({ length: 7 }, (_, i) => ({
      liked: { id: { ne: `x${i}` } },
    }));

    const { data } = await r.execute(
      {
        query:
          "query ($where: UserWhereInputArgument) { users(where: $where) { id } }",
        variables: { where: { AND: liked } },
      },
      {},
    );

    expect(data.users.map((u: any) => u.id).sort()).toEqual(["ada", "bob"]);
    // a query joins ten tables at most
    const read = db.statements.findLast((sql) => sql.includes("EXISTS"))!;
    expect(read.split(" IS TRUE)")).toHaveLength(3);
  });

  test("rules go by them, on every way to the rows", async () => {
    const ruled = await setup({ ruled: true });
    const data = await ruled.run(
      `{ posts { id } users { id liked { id } } resolvedUsers { id liked { id } } sqlPosts
         byHidden: users(where: { liked: { id: { eq: "a1" } } }) { id } }`,
    );

    const visible = { ada: ["b1"], bob: ["b1"], cleo: [] };
    expect(data.posts).toEqual([{ id: "b1" }]);
    expect(idsOf(data.users, "liked")).toEqual(visible);
    expect(idsOf(data.resolvedUsers, "liked")).toEqual(visible);
    expect(data.sqlPosts).toEqual(["b1"]);
    expect(data.byHidden).toEqual([]);
  });

  describe("connect over the rows between that the caller may read", () => {
    const nothing = {
      liked: { ada: [], bob: [], cleo: [] },
      likedBy: { a1: [], a2: [], b1: [] },
      likers: [],
    };

    const bobs = {
      liked: { ada: [], bob: ["a1", "a2", "b1"], cleo: [] },
      likedBy: { a1: ["bob"], a2: ["bob"], b1: ["bob"] },
      likers: ["bob"],
    };

    test.each([
      ["none without a rule", () => {}, nothing],
      [
        "those of a rule",
        (likes: any) => likes.allow("read").when({ where: { userId: "bob" } }),
        bobs,
      ],
      [
        "those of a filter in code",
        (likes: any) => {
          likes.allow("read");
          likes
            .filter("read")
            .by(({ entities }: any) =>
              entities.filter((like: any) => like.userId === "bob"),
            );
        },
        bobs,
      ],
      [
        "none that hide what they join on",
        (likes: any) => likes.allow("read").when({ columns: { userId: true } }),
        nothing,
      ],
      [
        "those that show what they join on",
        (likes: any) => {
          likes.allow("read").when({ columns: { userId: true } });
          likes.allow("read").when({ where: { userId: "bob" } });
        },
        bobs,
      ],
    ])("%s", async (_, readLikes, { liked, likedBy, likers }) => {
      const locked = await setup({ readLikes });
      const data = await locked.run(
        `{ users { id liked { id } } resolvedUsers { id liked { id } } posts { id likedBy { id } }
           likers: users(where: { liked: { id: { eq: "b1" } } }) { id }
           others: users(where: { NOT: { liked: { id: { eq: "b1" } } } }) { id } }`,
      );

      const ids = (rows: any[]) => rows.map((row) => row.id).sort();
      expect(idsOf(data.users, "liked")).toEqual(liked);
      expect(idsOf(data.resolvedUsers, "liked")).toEqual(liked);
      expect(idsOf(data.posts, "likedBy")).toEqual(likedBy);
      expect(ids(data.likers)).toEqual(likers);
      expect(ids(data.others)).toEqual(
        ["ada", "bob", "cleo"].filter((id) => !likers.includes(id)),
      );
    });

    test("but rules and code see all of them", async () => {
      const locked = await setup({ ruled: true, readLikes: () => {} });
      expect(await locked.run('{ posts { id } likers(post: "b1") }')).toEqual({
        posts: [{ id: "b1" }],
        likers: ["ada", "bob"],
      });
    });

    test("and live queries that filter by them hear of new ones", async () => {
      const own = await setup();
      const sub = own.r.subscribe(
        {
          query:
            'subscription { users(where: { liked: { id: { eq: "a1" } } }) { id } }',
        },
        {},
      );

      const next = async () => (await sub.next()).value.data.users;
      expect(await next()).toEqual([{ id: "bob" }]);

      await own.db.delete(likes).where(eq(likes.postId, "a1"));
      own.r.changed("likes");
      expect(await next()).toEqual([]);
      await sub.return!();
    });
  });

  test("subscriptions hear of new pairs", async () => {
    const sub = r.subscribe(
      { query: 'subscription { user(id: "cleo") { liked { id } } }' },
      {},
    );

    const next = async () => (await sub.next()).value.data.user.liked;
    expect(await next()).toEqual([]);

    await db.insert(likes).values({ userId: "cleo", postId: "a1" });
    r.changed("likes");
    expect(await next()).toEqual([{ id: "a1" }]);

    await db.delete(likes).where(eq(likes.userId, "cleo"));
    r.changed("likes");
    expect(await next()).toEqual([]);
    await sub.return!();
  });
});
