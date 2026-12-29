import { rumble } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { db } from "./db/db";
import { posts } from "./db/schema";

/*

  To use rumble, you first need to define a drizzle database schema and instance.
  If you are unfamiliar with this, please follow the excellent getting started guide
  in the drizzle docs: https://orm.drizzle.team/docs/get-started

  You can find the ones of this example in ./db. There is also a simple data seed defined
  at ./db/seed.ts, which `bun run setup` runs after creating the tables.

  This file shows how to build a small api from start to end. The other files next to it
  each show one topic in detail.

*/

/*

  Next, we can create a rumble instance. It offers everything you need to define
  your abilities, objects, queries and mutations.

*/

const r = await rumble({
  db,
  // this is how we can define a context callback
  // it takes the request as an argument and returns the objects you want in the request context
  // similar to the context callback in express or similar frameworks
  context(_request) {
    return {
      // for our usecase we simply mock a user ID to be set in the context
      // this will allow us to perform permission checks based on who the user is
      userId: 2,
    };
  },
  // makes GraphiQL available. By default this is only the case with NODE_ENV=development
  apiDocs: true,
  // see ./production.ts for the other options
});

/*

  Next we will define some abilities. Abilities are things which users are allowed to do.
  They consist of an action and, optionally, a condition.

  You can imagine abilities as an instruction to rumble: If this is the case, allow that.
  You can define as many as you want. Rumble will collect them and apply them to everything
  which happens in our app.

*/

// users can see and edit themselves
r.abilities.users
  .allow(["read", "update", "delete"])
  .when(({ context }) => ({ where: { id: context.userId } }));

// everyone can read posts
r.abilities.posts.allow("read");

// or define a static condition
// r.abilities.posts.allow("read").when({ where: { published: true } });

// only the author can update or delete a post
r.abilities.posts
  .allow(["update", "delete"])
  .when(({ context }) => ({ where: { authorId: context.userId } }));

// a more elaborate example: we can do various things based on who is asking
r.abilities.comments.allow("read").when(({ context: { userId } }) => {
  if (userId === 1) {
    return "allow"; // everything is allowed
  }

  if (userId === 2) {
    return { where: { post: { authorId: userId } } }; // something allowed under a certain condition
  }

  return undefined; // nothing is allowed
});

// in case you need checks which the database can't do, you can use the application level filters
// these are functions which run after the database query has completed
// simply return what the user is allowed to see and rumble will take care of the rest
r.abilities.posts.filter("read").by(async ({ context: _context, entities }) => {
  // await someAsyncCheck()
  // we could apply filters here
  return entities;
});

/*

  Now we need to define the objects which will be returned by our queries and mutations.
  The `implementObject` helper will expose all columns and relations and apply the above abilities,
  so you don't have to worry about data getting returned which the caller should not be able to see.

*/

const User = r.implementObject({
  table: "users",
  fields: (t) => ({
    // the user should have the "greeting" field in addition to the default fields
    greeting: t.field({
      type: "String",
      args: {
        amount: {
          type: "Int",
          nullable: true,
          description: "Any number you like",
        },
      },
      resolve: ({ parent, args }) =>
        `Hello ${parent.name}, you have provided the number: ${args.amount}`,
    }),
  }),
});

const Post = r.implementObject({ table: "posts" });
r.implementObject({ table: "comments" });

/*

  Now we need a way to fetch the users and posts from the database.
  The `implementQuery` helper offers a query for a list and one for a single row, with
  permissions, filtering, sorting and paging. Both can also be used as subscriptions.

  {
    posts(where: { title: { ilike: "hello%" } }, orderBy: { title: asc, THEN: { id: desc } }, limit: 10) {
      title
      author { name }
    }
  }

*/

r.implementQuery({ table: "users" });
r.implementQuery({ table: "posts" });
r.implementQuery({ table: "comments" });

// how many posts there are. The application level filters do not apply here,
// so rumble wants to know who may see it
r.implementCount({ table: "posts", isAllowed: () => true });

// of course you can also write your own queries
r.queryField("postsOfAuthor", {
  type: [Post],
  args: { authorId: "Int" },
  // `guarded` works similar to a drizzle query, but applies the abilities of the caller
  resolve: ({ args, guarded }) =>
    guarded.posts.findMany({ where: { authorId: args.authorId } }),
});

/*

  Finally, we want to implement the mutations so we can actually edit some data.
  Writes with `guarded` check the abilities, too, and all subscriptions automatically
  get notified if necessary.

*/

r.mutationField("updateUsername", {
  type: User,
  args: { userId: "Int", newName: "PersonName" },
  // throws a NOT_FOUND error if the caller can't update that user
  resolve: ({ args, guarded }) =>
    guarded.users.updateOne({
      where: { id: args.userId },
      set: { name: args.newName },
    }),
});

// you can still use drizzle directly, but this checks no abilities
export async function importPost(title: string) {
  const [post] = await db
    .insert(posts)
    .values({ title })
    .returning({ id: posts.id });

  // manually notify subscribers about changes to this entity
  r.inserted("posts", [post!.id]);
}

/*

  Now we can start the server and take a look at our api.

*/

serve({ port: 3000, fetch: r.handle, websocket: r.websocketHooks });
console.info("Visit http://localhost:3000/graphql");

/*

  In case you use TypeScript for your frontend, rumble can generate a client for you.
  See ./client.ts for how to use it.

*/

await r.clientCreator({
  outputPath: "./src/generated-client",
  apiUrl: "http://localhost:3000/graphql",
});
