import { RumbleError, rumble, scalar } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { db } from "./db/db";
import { Slug } from "./db/schema";

/*

  How to use types other than those of your tables.

*/

const r = await rumble({ db, apiDocs: true });

r.abilities.posts.allow("read");
const Post = r.implementObject({ table: "posts" });
r.implementQuery({ table: "posts" });

/*

  Available out of the box are "String", "Int", "Float", "Boolean", "ID", "DateTime", "Date", "JSON", "BigInt"
  and "Decimal", as well as some which check their values: "EmailAddress", "PhoneNumber", "PersonName"
  and "AddressInput" (use "Address" to return one).

  Everything is required unless you mark it as nullable. Put a type in brackets for a list.

*/

r.queryField("add", {
  type: "Int",
  args: { numbers: ["Int"], start: { type: "Int", nullable: true } },
  resolve: ({ args }) =>
    args.numbers.reduce((sum, number) => sum + number, args.start ?? 0),
});

/*

  You can create your own scalars. `parse` checks and converts what clients send.

*/

const Euros = scalar("Euros", {
  // we calculate in cents, clients send and receive euros
  parse: (value) => {
    const cents = Math.round(Number(value) * 100);
    if (Number.isNaN(cents)) {
      throw new RumbleError("Not an amount of money");
    }

    return cents;
  },
  serialize: (cents) => cents / 100,
  // used for the generated client and the REST docs
  jsonSchema: { type: "number" },
});

r.queryField("withTax", {
  type: Euros,
  args: { price: Euros },
  resolve: ({ args }) => Math.round(args.price * 1.19),
});

/*

  A scalar can also be the type of a column. See `Slug` in ./db/schema.ts. The column then has this type
  in the api, and filters and writes check their values. There are `emailAddress()`, `phoneNumber()` and
  `personName()` as well. They are text columns, so you can switch without a migration.

*/

r.queryField("postBySlug", {
  type: Post,
  nullable: true,
  args: { slug: Slug },
  resolve: ({ args, guarded }) =>
    guarded.posts.findFirst({ where: { slug: args.slug } }),
});

/*

  Enums, inputs and objects. Enums of your drizzle schema are added automatically.

*/

const Unit = r.enumType("Unit", { values: ["CELSIUS", "FAHRENHEIT"] });

const Place = r.inputType("Place", {
  fields: { latitude: "Float", longitude: "Float" },
  // optionally check or convert the input
  validate: (place) => {
    if (Math.abs(place.latitude) > 90) {
      throw new RumbleError("There is no such place on earth");
    }

    return place;
  },
});

const Weather = r.objectType("Weather", {
  fields: { temperature: "Float", unit: Unit },
});

r.queryField("weather", {
  type: Weather,
  args: { place: Place, unit: Unit },
  resolve: ({ args }) => ({
    temperature: args.unit === "CELSIUS" ? 20 : 68,
    unit: args.unit,
  }),
});

/*

  If a field of an object takes time to load, return a function for it. It is only called when a client
  requests the field. What you `await` before you return the object is always loaded.

*/

const Report = r.objectType("Report", {
  fields: { createdAt: "DateTime", titles: ["String"] },
});

r.queryField("report", {
  type: Report,
  resolve: ({ guarded }) => ({
    createdAt: new Date(),
    titles: async () => {
      const posts = await guarded.posts.findMany();
      return posts.map((post) => post.title);
    },
  }),
});

/*

  The types and queries are named like your tables. Use `refName` in `implementObject`, or `listName` and
  `singleName` in `implementQuery`, to change that.

  Some things to know about the values of your columns:

  - A `numeric` is a "Decimal" and arrives as text, so no digit gets lost. With `mode: "number"` it is a "Float".
  - Large "BigInt" values are sent as text, since JavaScript clients would round them.
  - If your database has an enum with values GraphQL does not allow (`in-progress`), it becomes a scalar.
  - Times are compared by the millisecond, as clients can't see the microseconds of postgres.

*/

serve({ port: 3000, fetch: r.handle, websocket: r.websocketHooks });
console.info("Visit http://localhost:3000/graphql");
