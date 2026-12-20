import { createServer, type IncomingMessage } from "node:http";
import { buffer } from "node:stream/consumers";
import { drizzle } from "drizzle-orm/node-postgres";
import { RumbleError, rumble } from "../../lib/ts";
import { relations } from "./db/relations";
import { posts } from "./db/schema";

/*

  To use rumble, you first need a drizzle database schema and an instance created with
  its relations. If you are unfamiliar with this, please follow the getting started guide
  in the drizzle docs: https://orm.drizzle.team/docs/get-started

  For this example there is a simple data seed at ./db/seed.ts (`bun run dev:example:seed`).

*/

export const db = drizzle(
  "postgres://postgres:postgres@localhost:5432/postgres",
  { relations },
);

/*

  Next, we create a rumble instance. It loads the engine, so it is awaited. The instance
  offers everything to describe abilities, objects, queries and mutations.

*/

const r = await rumble({
  db,
  // the context callback gets the request and returns what your abilities and
  // resolvers need to know about the caller
  context(_request) {
    // for this example we mock a signed in user
    return { userId: 2 };
  },
  // GraphiQL, introspection and the REST explorer; on by default when NODE_ENV is "development"
  apiDocs: true,
  // fuzzy search (pg_trgm) on list queries
  // search: true,
  // a REST API from the same schema: QUERY or GET /api/users, GET /api/user/{id}, /api/openapi.json
  rest: true,
});

/*

  Abilities are things callers are allowed to do: an action and, optionally, a condition.
  Conditions are filters built from the table's columns and relations. They apply to every
  read and write rumble does for a caller, nested relations included.

*/

// users can see and edit themselves
r.abilityBuilder.users
  .allow(["read", "update", "delete"])
  .when(({ userId }) => ({ where: (u) => u.id.eq(userId) }));

// everyone can read posts
r.abilityBuilder.posts.allow("read");

// only the author can update or delete a post
r.abilityBuilder.posts
  .allow(["update", "delete"])
  .when(({ userId }) => ({ where: (p) => p.authorId.eq(userId) }));

// a condition can decide more elaborately: a filter, "allow" for everything, or nothing
r.abilityBuilder.comments.allow("read").when(({ userId }) => {
  if (userId === 1) return "allow";
  if (userId === 2) return { where: (c) => c.post.authorId.eq(userId) };
  return undefined;
});

// you can also grant only some columns, for every row or per condition
// r.abilityBuilder.users.allow("read").when({ columns: ["id", "name"] });

// application level filters run after the database query, for checks SQL can't do
// (an external permission service, for example); `prefetch` starts that work in parallel
r.abilityBuilder.posts
  .filter("read")
  .prefetch(async ({ context: _context }) => ({ somePrefetch: "data" }))
  .by(({ entities, prefetched: _prefetched }) => entities);

/*

  Next we implement the GraphQL types. `implementObject` exposes the table's columns and
  relations, each read through the caller's abilities. Custom fields go next to them.

*/

const User = r.implementObject({
  table: "users",
  fields: {
    greeting: {
      type: "String!",
      args: { amount: "Int!" },
      resolve: (user, { amount }) =>
        `Hello ${user.name}, you have provided the number: ${amount}`,
    },
  },
});
const Post = r.implementObject({ table: "posts" });
r.implementObject({ table: "comments" });

/*

  Queries: `implementQuery` adds a list query with where, orderBy, limit and offset arguments
  (`users`), a single row query (`user(id)`), and a live query twin of both
  (`subscription { users }` sends the result again whenever it may have changed).

*/

r.implementQuery({ table: "users" });
r.implementQuery({ table: "posts" });
r.implementQuery({ table: "comments" });
r.implementCount({ table: "posts" });

// your own queries read through the caller's abilities with the `db` tool
r.queryField("postsOfAuthor", {
  type: [Post],
  args: { authorId: "Int!" },
  resolve: (_root, { authorId }, _ctx, { db }) =>
    db.posts.findMany({ where: (p) => p.authorId.eq(authorId) }),
});

/*

  Mutations: writes through `db` check the caller's abilities too, and live queries hear
  of them without you announcing anything.

*/

r.mutationField("updateUsername", {
  type: User,
  args: { userId: "Int!", newName: "String!" },
  resolve: async (_root, { userId, newName }, _ctx, { db }) => {
    const [user] = await db.users.update({
      where: (u) => u.id.eq(userId),
      set: { name: newName },
    });
    if (!user) {
      throw new RumbleError("No such user.", { code: "NOT_FOUND" });
    }
    return user;
  },
});

// your own drizzle queries and rumble's writes can share one transaction
r.mutationField("deleteOwnPosts", {
  type: "Int!",
  resolve: (_root, _args, { userId }, { transaction }) =>
    transaction(async ({ db, abilities, drizzle }) => {
      // the caller's ability as a drizzle condition
      const canDelete = await abilities.posts.sql("delete");
      const own = await drizzle.query.posts.findMany({
        where: { authorId: userId, RAW: canDelete },
        columns: { id: true },
      });
      const deleted = await db.posts.delete({
        where: (p) => p.id.in(own.map((p) => p.id)),
      });
      return deleted.length;
    }),
});

// after raw SQL that bypasses rumble, announce the change so live queries run again
export async function importPost(content: string) {
  const [post] = await db
    .insert(posts)
    .values({ content })
    .returning({ id: posts.id });
  r.inserted("posts", [post!.id]);
}

/*

  `handle` is a fetch handler (Request in, Response out) for GraphQL over GET and POST,
  subscriptions over server-sent events, GraphiQL, REST and MCP. With Bun or Deno pass it
  to the server directly (`Bun.serve({ fetch: r.handle })`); here we bridge node:http.

*/

// node:http hands over its request as a stream: turn it into a fetch Request
async function toRequest(req: IncomingMessage) {
  const hasBody = req.method !== "GET" && req.method !== "HEAD";
  return new Request(`http://${req.headers.host}${req.url}`, {
    method: req.method,
    headers: req.headers as Record<string, string>,
    body: hasBody ? new Uint8Array(await buffer(req)) : undefined,
  });
}

const server = createServer(async (req, res) => {
  const response = await r.handle(await toRequest(req));
  res.writeHead(response.status, Object.fromEntries(response.headers));
  // streamed, so live queries over server-sent events work too
  for await (const chunk of response.body ?? []) res.write(chunk);
  res.end();
});
server.listen(3000, () => {
  console.info("Visit http://localhost:3000/graphql (REST at /api)");
});

/*

  In development, rumble writes a typed client for the API: queries, live queries,
  mutations and subscriptions on urql, with types from the schema.

*/

await r.clientCreator({
  rumbleImportPath: "../../../lib/ts/client",
  outputPath: "./example/src/generated-client",
  apiUrl: "http://localhost:3000/graphql",
});

// it can then be used like this:
//
// import { client } from "./generated-client/client";
//
// const users = client.liveQuery.users({ id: true, name: true });
// users.subscribe((s) => console.info(s));
