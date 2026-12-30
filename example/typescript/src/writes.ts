import { Filter, RumbleError, rumble } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { count, eq } from "drizzle-orm";
import { db } from "./db/db";
import { posts, users } from "./db/schema";

/*

  How to create, update and delete data.

*/

const r = await rumble({
  db,
  apiDocs: true,
  context: () => ({ userId: 2 }),
});

r.abilities.users.allow("read");
r.abilities.posts
  .allow(["read", "create", "update", "delete"])
  .when(({ context }) => ({ where: { authorId: context.userId } }));

const Post = r.implementObject({ table: "posts" });
r.implementObject({ table: "users" });
r.implementQuery({ table: "posts" });

/*

  `guarded` has a set of functions for each table. They check the abilities of the caller,
  before and after the change. So with the above abilities you can neither create a post for
  someone else nor give yours away.

  The abilities are not asked again for each call. If a resolver changes what they depend on, e.g. the role
  of the caller, `guarded` goes by the old ones until it is done.

  Subscriptions hear of these writes automatically.

*/

r.mutationField("createPost", {
  type: Post,
  args: { title: "String" },
  resolve: async ({ args, context, guarded }) => {
    if (args.title.length < 3) {
      // clients can read the message of a RumbleError. For any other error they get "Unexpected error."
      throw new RumbleError("Please use a longer title", {
        code: "BAD_REQUEST",
      });
    }

    const [post] = await guarded.posts.insert([
      { title: args.title, authorId: context.userId },
    ]);

    return post!;
  },
});

r.mutationField("deletePost", {
  type: Post,
  args: { id: "Int" },
  // `updateOne` and `deleteOne` change exactly one row and return it. If there is none which the
  // caller may change, they throw a NOT_FOUND error. `update` and `delete` take any amount of rows
  resolve: ({ args, guarded }) =>
    guarded.posts.deleteOne({ where: { id: args.id } }),
});

r.mutationField("publishAll", {
  type: "Int",
  resolve: ({ guarded }) =>
    guarded.posts.update({
      // an empty `where` is an error. If you really want every row (which the caller may change), say so
      where: Filter.always(),
      set: { published: true },
      // only returns the number of rows, which is a lot faster if there are many
      returning: false,
    }),
});

/*

  With `transaction`, either everything happens or nothing. `tx` is the usual transaction of drizzle
  for your own queries. Use the `guarded` which the callback receives, not the one of the resolver.
  If you throw, everything is rolled back.

  As a second argument it takes the config of drizzle's transactions, e.g. `{ isolationLevel: "serializable" }`.
  Be ready to run such a transaction again: if another one was faster, `transaction` throws a CONFLICT.

*/

r.mutationField("replaceDrafts", {
  type: Post,
  args: { title: "String" },
  resolve: ({ args, context, transaction }) =>
    transaction(async ({ guarded, tx }) => {
      await guarded.posts.delete({ where: { published: false } });

      const [author] = await tx
        .select()
        .from(users)
        .where(eq(users.id, context.userId));

      const [post] = await guarded.posts.insert([
        {
          title: `${args.title} by ${author!.name}`,
          published: false,
          authorId: context.userId,
        },
      ]);

      return post!;
    }),
});

/*

  Your own drizzle queries check nothing. `sql` gives you the abilities of the caller as a condition.
  It does not know about hidden columns and application level filters.

*/

r.queryField("amountOfPosts", {
  type: "Int",
  resolve: async ({ guarded }) => {
    const canRead = await guarded.posts.sql("read");
    const [result] = await db
      .select({ amount: count() })
      .from(posts)
      .where(canRead());

    return result!.amount;
  },
});

/*

  Some errors clients may get from writes:

  - NOT_FOUND: there is no such row, or the caller may not change it
  - FORBIDDEN: the row would look different after the change than the abilities allow
  - CONFLICT: a unique value is already taken, or other rows still refer to the row you want to delete, or
    another transaction changed the row meanwhile (only with a stricter isolation level)
  - BAD_REQUEST: a value is missing or refers to a row which does not exist
  - TIMEOUT: another transaction has locked the row for more than 10 seconds (see `limits.writeWaitMs`)

  A CONFLICT tells the caller that a row exists, even if they may not read it. If that is a secret,
  e.g. for the email addresses in a sign up, catch the error.

  Deleting a row which others refer to does whatever your foreign keys say (`onDelete`).

  If a mutation returns a row which it deleted, delete it with `guarded`. rumble can't read
  the row again otherwise.

  NOTE: Writes need transactions, so create your drizzle instance with a pool of at least two connections,
  not with a single client.

*/

serve({ port: 3000, fetch: r.handle, websocket: r.websocketHooks });
console.info("Visit http://localhost:3000/graphql");
