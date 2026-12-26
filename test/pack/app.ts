// Type-checks against the published .d.ts files. What `setup` returns also has
// to be nameable in a declaration file.
import { RumbleError, rumble } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";

const person = pg.pgTable("person", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
});

const db = drizzle({
  connection: "postgres://x",
  relations: defineRelations({ person }),
});

export async function setup() {
  const r = await rumble({
    db,
    limits: { maxDepth: 8 },
    compression: false,
    context: () => ({ userId: "u1" }),
  });

  r.abilities.person
    .allow("read")
    .when(({ context: { userId } }) => r.fields.person.id.eq(userId));

  const Person = r.implementObject({ table: "person" });
  const Mood = r.enumType("Mood", { values: ["HAPPY", "SAD"] });
  const Pet = r.objectType("Pet", { fields: { name: "String", mood: Mood } });

  const handler: (req: Request) => Promise<Response> = r.handle;
  serve({ manual: true, fetch: r.handle, websocket: r.websocketHooks });
  return {
    r,
    Person,
    Mood,
    Pet,
    handler,
    error: new RumbleError("no", { code: "FORBIDDEN" }),
  };
}

// the generated client (written by app.mjs) types its results
// fallow-ignore-next-line unresolved-import
import { client } from "./generated/client.js";

export async function readPerson() {
  const person = await client.query.person({
    __args: { id: "p1" },
    name: true,
  });

  const name: string = person.name;
  return name;
}
