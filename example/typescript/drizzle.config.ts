import { defineConfig } from "drizzle-kit";
import { databaseUrl } from "./src/db/url";

export default defineConfig({
  out: "./drizzle",
  schema: "./src/db/schema.ts",
  dialect: "postgresql",
  // leaves the other tables of the database alone
  tablesFilter: ["users_table", "posts_table", "comments_table"],
  dbCredentials: { url: databaseUrl },
});
