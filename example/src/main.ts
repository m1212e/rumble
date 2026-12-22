import { createServer, type IncomingMessage } from "node:http";
import { buffer } from "node:stream/consumers";
import { drizzle } from "drizzle-orm/node-postgres";
import { rumble } from "../../lib/ts";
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

  Next, we create a rumble instance.
  It offers everything to describe abilities, objects, queries and mutations.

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
  // ...other global options go here
});

/*

  Abilities are things callers are allowed to do: an action and, optionally, a condition.
  Conditions are filters built from the table's columns and relations. They apply to every
  read and write rumble does for a caller, nested relations included.

*/

// users can see and edit themselves
r.abilityBuilder.users
  .allow(["read", "update", "delete"])
  .when(({ userId }) => ({ where: { id: userId } }));

// everyone can read posts
r.abilityBuilder.posts.allow("read");

// only the author can update or delete a post
r.abilityBuilder.posts
  .allow(["update", "delete"])
  .when(({ userId }) => ({ where: { authorId: userId } }));

// a condition can decide more elaborately: a filter, "allow" for everything, or nothing
r.abilityBuilder.comments.allow("read").when(({ userId }) => {
  if (userId === 1) return "allow"; // everything is allowed
  if (userId === 2) return { where: { post: { authorId: userId } } }; // something allowed under a certain condition
  return undefined; // nothing is allowed
});

// you can also grant only some columns, for every row or per condition
// r.abilityBuilder.users.allow("read").when({ columns: ["id", "name"] });

// application level filters run after the database query, for checks SQL can't do
// (an external permission service, for example); `prefetch` starts that work in parallel
r.abilityBuilder.posts
  .filter("read")
  .prefetch(async ({ context: _context }) => ({ somePrefetch: "data" }))
  .by(({ entities, prefetched: _prefetched }) => {
    // we could do some filtering based on what _prefetched contains
    return entities;
  });

/*

  Next we implement the GraphQL types. `implementObject` exposes the table's columns and
  relations, each read through the caller's abilities. Custom fields go next to them.

*/

const User = r.implementObject({
  table: "users",
  fields: (t) => ({
    // some custom field, next to the default ones
    greeting: t.field({
      type: "String",

      args: { amount: { type: "Int", nullable: true, description: "abc" } },
      resolve: ({ parent: user, args: { amount } }) => {
        // return {text: `Hello ${user.name}, you have provided the number: ${amount}`};
        return `Hello ${user.name}, you have provided the number: ${amount}`;
      },
    }),
  }),
});
const Post = r.implementObject({ table: "posts" });
r.implementObject({ table: "comments" });

/*

  Queries: `implementQuery` adds a list query with where, orderBy, limit and offset arguments,
  and a single row query, and a subscription twin of both.

*/

r.implementQuery({ table: "users" });
r.implementQuery({ table: "posts" });
r.implementQuery({ table: "comments" });
r.implementCount({ table: "posts" });

// `guarded` reads and writes with the caller's abilities: use it wherever it can express
// what you need, and your own drizzle instance for the rest
r.queryField("postsOfAuthor", {
  type: [Post],
  args: { authorId: "Int" },
  resolve: ({ args: { authorId }, guarded }) =>
    guarded.posts.findMany({ where: { authorId } }),
});

/*

  Mutations: writes through `guarded` check the caller's abilities too, and subscriptions hear
  of them without you announcing anything.

*/

r.mutationField("updateUsername", {
  type: User,
  args: { userId: "Int", newName: "String" },
  resolve: async ({ args: { userId, newName }, guarded }) => {
    // throws a NOT_FOUND error when the caller can't update that user
    const [user] = await guarded.users.updateOrThrow({
      where: { id: userId },
      set: { name: newName },
    });
    return user;
  },
});

// your own drizzle queries (`tx`, which checks no abilities) and guarded writes can share
// one transaction
r.mutationField("deleteOwnPosts", {
  type: "Int",
  resolve: ({ context: { userId }, transaction }) =>
    transaction(async ({ guarded, tx }) => {
      // the caller's ability as a drizzle condition
      const canDelete = await guarded.posts.sql("delete");
      const own = await tx.query.posts.findMany({
        where: { authorId: userId, RAW: canDelete },
        columns: { id: true },
      });
      const deleted = await guarded.posts.delete({
        where: { id: { in: own.map((p) => p.id) } },
      });
      return deleted.length;
    }),
});

// after raw SQL that bypasses rumble, announce the change so subscriptions run again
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
  // streamed, so subscriptions over server-sent events work too
  for await (const chunk of response.body ?? []) res.write(chunk);
  res.end();
});
server.listen(3000, () => {
  console.info("Visit http://localhost:3000/graphql (REST at /api)");
});

/*

  In development, rumble writes a typed client for the API: queries,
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
// const users = await client.subscribe.users({ id: true, name: true });
// users.subscribe((s) => console.info(s));
