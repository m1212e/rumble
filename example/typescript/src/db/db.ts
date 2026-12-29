import { drizzle } from "drizzle-orm/node-postgres";
import { relations } from "./relations";
import { databaseUrl } from "./url";

export const db = drizzle(databaseUrl, { relations });
