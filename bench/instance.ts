// The bench instance: users, posts and comments behind one of the ability
// scenarios of bench/run.ts, answering through the full HTTP handler.
import { drizzle } from "drizzle-orm/node-postgres";
import type { Pool } from "pg";
import { rumble } from "../lib/ts";
import { relations } from "../test/db/relations";

export type Scenario = "open" | "dynamic" | "columnMask" | "relational";

export async function makeInstance(pool: Pool, scenario: Scenario) {
  const db = drizzle({ client: pool, relations });
  const r = await rumble({
    db,
    // the lists of 500 rows
    defaultLimit: null,
    apiDocs: true,
    compression: false,
    context: (request) => ({
      userId: request.headers.get("x-user-id") ?? "",
    }),
  });

  const ab = r.abilities;
  ab.posts.allow("read");

  if (scenario === "relational") {
    // comments of posts the viewer wrote, a rule through a relation
    ab.comments.allow("read").when(({ context: { userId } }) => ({
      where: (c) => c.post.ownerId.eq(userId),
    }));
  } else {
    ab.comments.allow("read");
  }

  if (scenario === "dynamic") {
    ab.users.allow("read").when(({ context: { userId } }) => ({
      where: (u) => u.id.ne(`not-${userId}`),
    }));
  } else if (scenario === "columnMask") {
    ab.users
      .allow("read")
      .when(({ context: { userId } }) => ({ where: (u) => u.id.eq(userId) }));

    ab.users.allow("read").when({ columns: ["id", "firstName", "lastName"] });
  } else {
    ab.users.allow("read");
  }

  r.implementObject({ table: "users", refName: "User" });
  r.implementObject({ table: "posts", refName: "Post" });
  r.implementObject({ table: "comments", refName: "Comment" });
  r.implementQuery({ table: "users" });
  r.implementQuery({ table: "posts" });
  r.implementQuery({ table: "comments" });
  r.implementCount({ table: "users" });
  r.implementCount({ table: "comments" });

  return async (query: string, variables: unknown, userId: string) => {
    const res = await r.handle(
      new Request("http://bench/graphql", {
        method: "POST",
        headers: { "content-type": "application/json", "x-user-id": userId },
        body: JSON.stringify({ query, variables }),
      }),
    );

    return (await res.json()) as { data?: any; errors?: any[] };
  };
}
