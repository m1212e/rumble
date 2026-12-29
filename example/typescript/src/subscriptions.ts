import { postgresPubSub, rumble } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { eq } from "drizzle-orm";
import { db } from "./db/db";
import { posts } from "./db/schema";

/*

  How to keep clients up to date.

*/

const r = await rumble({
  db,
  apiDocs: true,
  context: () => ({ userId: 2 }),

  // OPTIONAL: Only needed if you run multiple instances of your server. It lets them hear of each others changes.
  // Use `redisPubSub({ publisher, subscriber })` instead if you have many instances or a lot of writes
  pubsub: postgresPubSub(db.$client),

  // OPTIONAL: End subscriptions after a while, the generated client starts them again by itself
  maxSubscriptionLifetimeSeconds: 60 * 60,

  // OPTIONAL: Changes within this time cause only one update
  subscriptionDebounceMs: 100,

  // OPTIONAL (experimental): Also notice writes which other programs make. Needs `wal_level = logical` in postgres.
  // If you turn it off again, drop its replication slot, otherwise postgres keeps the changes forever
  // changeFeed: true,
});

r.abilities.posts.allow(["read", "update"]);
const Post = r.implementObject({ table: "posts" });

/*

  Every query of this helper can be used as a subscription, too:

  subscription {
    posts(where: { published: { eq: true } }) { id title }
  }

  Abilities are checked again before each update, so callers who lose their rights stop getting data.
  If you give someone new rights, call `r.changed("posts")` so they see the additional rows right away.

*/

r.implementQuery({ table: "posts" });

r.mutationField("rename", {
  type: Post,
  args: { id: "Int", title: "String" },
  // writes through `guarded` notify the subscriptions automatically
  resolve: ({ args, guarded }) =>
    guarded.posts.updateOne({
      where: { id: args.id },
      set: { title: args.title },
    }),
});

/*

  If you change data without `guarded`, you need to notify the subscriptions yourself. There are
  also `inserted` and `deleted`, and `changed("posts")` in case you do not know the ids.

*/

export async function renameWithDrizzle(id: number, title: string) {
  await db.update(posts).set({ title }).where(eq(posts.id, id));
  r.updated("posts", [id]);
}

/*

  You can also stream your own events. `signal` aborts as soon as the client unsubscribes.

  subscription { countdown(from: 3) }

*/

r.subscriptionField("countdown", {
  type: "Int",
  args: { from: "Int" },
  subscribe: async function* ({ args, signal }) {
    for (let i = args.from; i >= 0 && !signal.aborted; i--) {
      yield i;
      await new Promise((resolve) => setTimeout(resolve, 1000));
    }
  },
});

/*

  In your own code you can subscribe without a server in between. Stop it with `break`.

*/

export async function logPosts() {
  const query = "subscription { posts { title } }";
  for await (const { data } of r.subscribe({ query }, { userId: 2 })) {
    console.info(data);
  }
}

// for your metrics
setInterval(
  () => console.info(`${r.activeSubscriptions()} subscriptions are running`),
  60_000,
);

serve({ port: 3000, fetch: r.handle, websocket: r.websocketHooks });
console.info("Visit http://localhost:3000/graphql");
