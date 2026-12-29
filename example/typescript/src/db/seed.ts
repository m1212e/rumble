import { sql } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as schema from "./schema";
import { databaseUrl } from "./url";

const db = drizzle(databaseUrl);

console.info("Resetting database...");
await db.execute(
  sql`truncate ${schema.users}, ${schema.posts}, ${schema.comments} restart identity cascade`,
);

console.info("Seeding...");

const [john, jane] = await db
  .insert(schema.users)
  .values([
    { name: "John Doe", email: "john@example.com" },
    { name: "Jane Doe", email: "jane@example.com" },
  ])
  .returning();

const posts = await db
  .insert(schema.posts)
  .values([
    { title: "Hello world", slug: "hello-world", authorId: john!.id },
    { title: "Hello again", slug: "hello-again", authorId: jane!.id },
    { title: "Draft of John", published: false, authorId: john!.id },
    { title: "Draft of Jane", published: false, authorId: jane!.id },
  ])
  .returning();

await db.insert(schema.comments).values([
  { text: "Nice post!", postId: posts[0]!.id, ownerId: jane!.id },
  { text: "Welcome back", postId: posts[1]!.id, ownerId: john!.id },
]);

console.info("Done seeding!");
process.exit(0);
