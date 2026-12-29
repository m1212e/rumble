import { rumble } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { EmptyFilter } from "drizzle-orm";
import { db } from "./db/db";

/*

  Everything you can do with abilities. See main.ts for the basics.

*/

const r = await rumble({
  db,
  apiDocs: true,
  // you can use actions of your own next to the usual ones
  actions: ["read", "create", "update", "delete", "moderate"],
  context(request) {
    // try it with different values of the x-user-id header. A real app would check a session here
    // and throw a `RumbleError` to refuse the request
    const userId = Number(request.headers.get("x-user-id") ?? 2);
    return { userId, isAdmin: userId === 1 };
  },
});

/*

  Abilities add up. Here, everyone sees the published posts, authors also see their drafts
  and admins see everything.

*/

r.abilities.posts.allow("read").when({ where: { published: true } });
r.abilities.posts
  .allow("read")
  .when(({ context }) =>
    context.isAdmin ? "allow" : { where: { authorId: context.userId } },
  );

/*

  An ability may grant only some columns. Everyone may read the names of the users, but only
  users themselves see all of their data.

  Relations work the same way: a row the caller may not read is left out, or null if it is a single one.
  If a relation goes `through` a table in between, the caller needs to be able to read that one as well.

  The hidden columns are null for everyone else. If a column is NOT NULL, asking for it is an error.
  Clients can't use hidden columns to filter, sort or search either.

*/

r.abilities.users.allow("read").when({ columns: ["id", "name"] });
r.abilities.users
  .allow("read")
  .when(({ context }) => ({ where: { id: context.userId } }));

/*

  A condition can follow relations. It can also be async, and you can set the maximum amount of rows
  a list returns. This replaces the `defaultLimit` of 100. `null` removes the limit.

*/

r.abilities.comments.allow("read").when(async ({ context }) => {
  // const teams = await permissions.teamsOf(context.userId);

  return {
    where: {
      // EmptyFilter leaves out a part of a condition on purpose. `undefined` would be an error,
      // since it might be a mistake which allows more than you wanted
      post: context.isAdmin ? EmptyFilter : { published: true },
      text: { isNotNull: true },
    },
    limit: 500,
  };
});

/*

  If you prefer functions over drizzle's filter objects, you can use the fields of the table.

*/

r.abilities.comments.allow("update").when(({ context, fields }) => ({
  where: fields.ownerId.eq(context.userId).and(fields.post.published.eq(true)),
}));

/*

  Your own actions work like the others. Pass them to `guarded` or to the helpers to use them.

*/

r.abilities.posts
  .allow("moderate")
  .when(({ context }) => (context.isAdmin ? "allow" : undefined));

/*

  Application level filters run after the database query, e.g. to ask another service.
  `prefetch` starts work which does not depend on the rows while the query is still running.
  If there are several filters, a row has to pass all of them.

*/

r.abilities.comments
  .filter("read")
  .prefetch(async () => ({ blockedWords: ["spam"] }))
  .by(({ entities, prefetched }) =>
    entities.filter(
      (comment) =>
        !prefetched.blockedWords.some((word) => comment.text.includes(word)),
    ),
  );

const Post = r.implementObject({ table: "posts" });
r.implementObject({ table: "users" });
r.implementObject({ table: "comments" });

r.implementQuery({ table: "posts" });
r.implementQuery({ table: "users" });
r.implementQuery({ table: "comments" });

// a count can't ask application level filters, so tell rumble who may see it
r.implementCount({
  table: "comments",
  isAllowed: ({ context }) => context.isAdmin,
});

r.mutationField("unpublish", {
  type: Post,
  args: { id: "Int" },
  resolve: ({ args, guarded }) =>
    guarded.posts.updateOne({
      where: { id: args.id },
      set: { published: false },
      action: "moderate",
    }),
});

serve({ port: 3000, fetch: r.handle, websocket: r.websocketHooks });
console.info("Visit http://localhost:3000/graphql");
