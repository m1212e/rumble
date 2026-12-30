# rumble

rumble is a combined ability and graphql builder built around [drizzle](https://orm.drizzle.team/docs/overview), inspired by [CASL](https://casl.js.org/v6/en/). It takes much of the required configuration off your shoulders and makes creating a GraphQL (or even REST or [MCP](https://modelcontextprotocol.io)) api very easy! Additionally it offers strong support for real time data via GraphQL subscriptions!

> Please note that drizzle hasn't reached a full stable release yet. rumble needs the release candidate named in the install command below.

> Using rumble and reading these docs requires some basic knowledge about drizzle and GraphQL. If you feel stuck, please make sure to familiarize yourself with those first!

> rumble only works with postgres.

> Comes with a fully TS based client to consume any GraphQL API. See the client docs at the end to learn about usage with rumble and independent usage with any GraphQL API.

This README covers the basics. The [examples](./example/typescript) show every feature with comments. Writing Rust? See [the Rust section](#rust).

## Getting started

If you are interested in a real world app thats using rumble (and is still work in progress) please see [CHASE](https://github.com/DeutscheModelUnitedNations/munify-chase).

First, install rumble into your project:

```sh
bun add @m1212e/rumble drizzle-orm@1.0.0-rc.6 graphql pg crossws srvx
npm i @m1212e/rumble drizzle-orm@1.0.0-rc.6 graphql pg crossws srvx
```

then call the rumble creator:

```ts
import { rumble } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { drizzle } from "drizzle-orm/node-postgres";
import { relations } from "./db/relations";

export const db = drizzle(
  "postgres://postgres:postgres@localhost:5432/postgres",
  { relations },
);

const r = await rumble({ db });

// everyone can read posts
r.abilities.posts.allow("read");

// the api offers the queries `posts` and `post`
r.implementObject({ table: "posts" });
r.implementQuery({ table: "posts" });

serve({ port: 3000, fetch: r.handle, websocket: r.websocketHooks });
```

Start it with `NODE_ENV=development` and visit http://localhost:3000/graphql to try your api in GraphiQL.

> If the creation of a drizzle instance with the schema definition seems unfamiliar to you, please see their excellent [getting started guide](https://orm.drizzle.team/docs/get-started)

The concepts rumble uses are described in the following sections:

## Abilities

Abilities are the way you define who can do things in your app. You can imagine an ability as `a thing that is allowed`. Abilities can be very wide and applied in general or precisely and narrowly scoped to very specific conditions. You create them with `r.abilities`. Nothing is allowed until an ability allows it, and if there are several for the same action, each of them adds to what is allowed. There are three kinds of abilities:

### Wildcard

Wildcard abilities allow everyone to do a thing. The `allow` call takes a single `action` or an array of `action` strings. The default actions are `read`, `create`, `update` and `delete`. You can customize them when calling the rumble initializer.

```ts
// everyone can read posts
r.abilities.posts.allow("read");

// everyone can read and create posts
r.abilities.posts.allow(["read", "create"]);
```

### Condition Object

Condition object abilities allow a thing under a certain, fixed condition which does not change. **Note, that the object has the same type as a drizzle query call.**

```ts
// everyone can read published posts
r.abilities.posts.allow("read").when({
  where: { published: true },
});
```

### Condition Function

Condition functions are functions that return condition objects. They are called for each request and can dynamically decide if something should be allowed or not. They receive the request context as a parameter to decide e.g. based on cookies or headers if something is allowed or not. They may be async.

```ts
// only the author can update posts
r.abilities.posts
  .allow(["update", "delete"])
  .when(({ context }) => ({ where: { authorId: context.userId } }));

r.abilities.posts.allow("read").when(({ context }) => {
  if (context.isAdmin) return "allow"; // everything
  if (!context.userId) return undefined; // nothing
  return { where: { authorId: context.userId } };
});
```

Conditions which may have been lost by accident, like `{}` or `{ where: { authorId: undefined } }`, are errors. They never allow everything.

> [!TIP]
> Every relation in a condition makes the query more expensive for the database. Keep conditions flat where you can.
> E.g. compare a foreign key column instead of going through the relation: `{ authorId: userId }` instead of `{ author: { id: userId } }`

### Column masks

An ability may also grant only some of the columns:

```ts
r.abilities.users
  .allow("read")
  .when(({ context }) => ({ where: { id: context.userId } })); // everything on the own row
r.abilities.users.allow("read").when({ columns: ["id", "name"] }); // only these on any other
```

On the other rows, the hidden columns are `null`. If a column is `NOT NULL`, asking for it on such a row is an error. Clients can't filter by values they are not allowed to read either, so `users(where: { email: { eq: "a@b.c" } })` does not reveal whose email that is.

> A relation needs the column it joins on. If callers may read `id` and `title` of a post but not `authorId`, its `author` is `null` for them. rumble logs a warning when this happens.

### Application level filters

In some cases you can't implement all your checks via a database query filter. Say, for example, you want to query an external api which handles your authorization, before you return the data to the user. This can be done with application layer filters. They can be set very similar to abilities:

```ts
r.abilities.users.filter("read").by(({ context, entities }) => {
  // const allowed = await queryExternalAuthorizationService(context.user, entities);

  // we could filter the list to only return the entities the user is allowed to see
  return entities;
});
```

Filters work in addition to abilities. They run on the rows the database returned, so a page of a list may come back shorter than its `limit`, or even empty, while there are more rows to come.

### Applying abilities

Everything the helpers below create applies your abilities automatically. No matter how many relations a client nests, it stays a single efficient SQL query with the abilities built right into it. In your own resolvers, use `guarded`. It reads and writes with the abilities of the caller:

```ts
r.queryField("myPosts", {
  type: [Post],
  resolve: ({ context, guarded }) =>
    guarded.posts.findMany({ where: { authorId: context.userId } }),
});
```

If you need more than `guarded` offers, e.g. joins or aggregates, you can use your drizzle instance and apply the abilities yourself:

```ts
const canRead = await guarded.posts.sql("read");
await db.select({ amount: count() }).from(posts).where(canRead());
```

> Your own drizzle queries check nothing by themselves. `sql()` only restricts the rows, it does not know about column masks or application level filters.

## Context & Configuration

The `rumble` initiator offers various configuration options which you can pass. Most importantly, the `context` provider function which creates the request context that is passed to your abilities and resolvers.

```ts
const r = await rumble({
  db,
  context(request) {
    return {
      // here you could instead read some cookies or HTTP headers to retrieve an actual userId
      userId: 2,
    };
  },
});
```

> `rumble` offers more config options, use intellisense or take a look at [the production example](./example/typescript/src/production.ts) if you want to know more.

The defaults are meant to be safe for production. The ones you are most likely to run into:

- A list returns at most 100 rows. Change it with `defaultLimit`, or per ability with `limit`.
- Queries may be 6 levels deep, among other limits you can set with `limits`.
- GraphiQL, introspection and the REST docs are only available in development. Turn them on with `apiDocs`.
- Clients only see the messages of a `RumbleError`. Any other error becomes "Unexpected error." and is logged, or passed to `onError`.
- There are no CORS headers unless you set `cors`.

With `NODE_ENV=development` the docs, the error messages and the limits on queries are open. rumble logs a warning for each query that production would refuse.

## Helpers

Rumble offers various helpers to make it easy and fast to implement your api. They automate a lot of the repetitive work for you while also automatically applying your abilities.

### implementObject

`implementObject` is a helper to implement an object with all its columns and relations. Don't worry about abilities, they are automatically applied. The helper returns the object reference which you can use in the rest of your api (like `type: [Post]` in the above code snippet). Every table needs a primary key. You can add your own fields:

```ts
const User = r.implementObject({
  table: "users",
  fields: (t) => ({
    greeting: t.field({
      type: "String",
      args: { word: { type: "String", nullable: true } },
      resolve: ({ parent, args }) => `${args.word ?? "Hello"} ${parent.name}`,
    }),
  }),
});
```

### implementQuery

The `implementQuery` helper is even simpler. It implements a query for a list and for a single row of the table, named as plural and singular of the tables name. The list can be filtered, sorted and paged.

```ts
r.implementQuery({
  table: "users",
});
```

```graphql
{
  users(where: { name: { ilike: "%a%" } }, orderBy: { name: asc }, limit: 10) {
    id
    posts {
      title
    }
  }
}
```

There is also `implementCount`, which adds e.g. `usersCount`.

### queryField and mutationField

For everything else you write your own fields:

```ts
r.mutationField("updateUsername", {
  type: User,
  args: { id: "Int", name: "String" },
  // throws a NOT_FOUND error if the caller can't update that user
  resolve: ({ args, guarded }) =>
    guarded.users.updateOne({
      where: { id: args.id },
      set: { name: args.name },
    }),
});
```

Everything is required unless you mark it as `nullable`. If several writes belong together, use the `transaction` your resolver receives next to `guarded`. See [the writes example](./example/typescript/src/writes.ts).

### Subscriptions

In case you want to use subscriptions, `rumble` has got you covered! The queries of `implementQuery` can also be used as subscriptions. They send the current result right away and again whenever it changes:

```graphql
subscription {
  users {
    name
  }
}
```

Writes through `guarded` notify the subscriptions by themselves. If you change data with your own drizzle queries, tell rumble about it:

```ts
await db.update(users).set({ name: "Ada" }).where(eq(users.id, 1));
r.updated("users", [1]);
```

> If you run multiple instances of your server, pass a `pubsub` so they hear of each others changes. rumble comes with `postgresPubSub` and `redisPubSub`. See [the subscriptions example](./example/typescript/src/subscriptions.ts), which also shows how to stream your own events.

### Enable search

rumble and its helpers offer out of the box search capabilities. You can activate this functionality by passing the `search` parameter to the `rumble` function.

```ts
const r = await rumble({
  db,
  search: true, // or { threshold: 0.2 } to adjust how similar a match has to be
});
```

This will add a search argument to all list queries and many relations. The best matches come first:

```graphql
{
  users(limit: 10, search: { term: "alice" }) {
    id
    name
  }
}
```

By default all text columns are searched, except those the caller may not read on every row. In case your table grows large, create an index for each of them, otherwise every search reads the whole table. See [the search example](./example/typescript/src/search.ts) for the indexes and for how to choose the searched columns.

### and more...

Clone [the examples](./example/typescript) and let intellisense guide you:

| Example                                                       | What it shows                                                                        |
| ------------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| [main.ts](./example/typescript/src/main.ts)                   | A small blog api from start to end                                                   |
| [abilities.ts](./example/typescript/src/abilities.ts)         | Everything abilities can do, your own actions included                               |
| [writes.ts](./example/typescript/src/writes.ts)               | Creating, updating and deleting, transactions, errors                                |
| [subscriptions.ts](./example/typescript/src/subscriptions.ts) | Your own events, several instances, changes made elsewhere                           |
| [search.ts](./example/typescript/src/search.ts)               | Fuzzy search and its indexes                                                         |
| [types.ts](./example/typescript/src/types.ts)                 | Your own scalars, enums, inputs and objects                                          |
| [rest.ts](./example/typescript/src/rest.ts)                   | A REST api with OpenAPI docs, and webhooks                                           |
| [mcp.ts](./example/typescript/src/mcp.ts)                     | Tools for AI agents, and how to hide data from them                                  |
| [production.ts](./example/typescript/src/production.ts)       | Limits, CORS, logs, tracing, error reporting, shutdown                               |
| [client.ts](./example/typescript/src/client.ts)               | The generated client: queries, subscriptions, server rendering, your own urql client |

## Running the server

`r.handle` is a fetch handler. It takes a `Request` and returns a `Response`, so it runs on Bun, Deno, Cloudflare Workers and in most frameworks. For WebSockets there are `r.websocketHooks`, made for [crossws](https://crossws.h3.dev), which serves both:

```ts
import { serve } from "crossws/server";

serve({ port: 3000, fetch: r.handle, websocket: r.websocketHooks });
```

To mount rumble in Express, use `toNodeHandler` from [srvx](https://srvx.h3.dev) and put it before any body parsers:

```ts
import { toNodeHandler } from "srvx/node";

app.use(toNodeHandler(r.handle));
```

Subscriptions also work without WebSockets, via server-sent events.

> Please run your server under something that restarts it, like docker, systemd or kubernetes. If the engine of rumble ever crashes, the process exits.

> Vercel's Edge runtime is not supported, use their Node.js runtime instead.

## Usage & client generation

You can use the GraphQL api with any client you like. However, rumble provides a generation api which can output a TypeScript client from a rumble instance. To perform a generation, use the exported function from your rumble instance like this:

```ts
await r.clientCreator({
  // where should the client files be generated to
  outputPath: "./src/generated-client",
  // where will the client be able to reach your api
  apiUrl: "http://localhost:3000/graphql",

  // in case you would like to perform some customization
  // to the underlying urql client, you can set

  // useExternalUrqlClient: "../client"

  // to point to your custom client
});
```

> The client uses [urql](https://nearform.com/open-source/urql/docs/basics/core/) under the hood. If you would like more info on how the internals work, please see their docs.

This way of generating code is especially helpful in monorepos, where it is convenient to output client code when running the server during development. If you do not use a monorepo and want to decouple the generation process, see below.

If there is no database when you generate the client, e.g. in a build step, create your drizzle instance with `drizzle.mock({ relations })`.

> The generated client contains metadata about the schema to function properly. Depending on the project and schema, this might be quite large and will increase bundle size. Additionally, this can provide sensitive information about the structure of your system. If you are concerned about this, it is recommended to use a different client.

An example usage might look like this:

```ts
import { client } from "./generated-client/client";

// fetches once
const posts = await client.query.posts({ id: true, title: true });

// waits for the first value and keeps it up to date
const users = await client.subscribe.users({ id: true, name: true });

// you can directly access the values of an awaited result
console.log(users[0]?.name);

const stop = users.subscribe((u) => console.log(u?.at(0)));
stop();
```

If the object a subscription returns may be `null`, it is in `.current`, so it can change from and to `null` later:

```ts
const draft = await client.subscribe.myDraft({ text: true });
console.log(draft.current?.text);
```

> [!IMPORTANT]
> A client belongs to one user, since it caches what the api answered. Call `client.reset()` after a login or logout, and use `createClient()` to make one per request when you render on a server. See [the client example](./example/typescript/src/client.ts).

> The client has special support for the svelte reactive state system (runes). If you read the result of a subscription inside a svelte effect context, you will get reactivity without subscribing to anything right out of the box. Please see [here](https://github.com/DeutscheModelUnitedNations/munify-chase/blob/f70c4484a92551b564c70603ebfd48d5b8cac637/src/lib/api/customClient.ts#L12) and [here](<https://github.com/DeutscheModelUnitedNations/munify-chase/blob/f70c4484a92551b564c70603ebfd48d5b8cac637/src/routes/app/(launcher)/%2Bpage.svelte#L9C9-L9C23>) for real world examples.

### Alternative decoupled client generation

As an alternative to use the client generator with a fully instantiated rumble instance, you can also import the `generateFromSchema` function from rumble and pass it a standard `GraphQLSchema` object to generate the client:

```ts
import { generateFromSchema } from "@m1212e/rumble/client/generate";

await generateFromSchema({
  // a schema object: https://github.com/graphql/graphql-js/blob/60ae6c48b9c78332bf3d6036e7d931a3617d0674/src/type/schema.ts#L130
  schema: yourGraphQLSchemaObject,
  outputPath: "./generated",
});
```

This might become handy in separate code bases for api and client. If you get the schema via introspection, use `getIntrospectionQuery({ specifiedByUrl: true })`, so the types of your own scalars are included.

## Rust

rumble is also available as a Rust crate, with [Toasty](https://github.com/tokio-rs/toasty) models in place of a drizzle schema. The concepts are the same. See [its README](./lib/crates/rumble/README.md) and [the Rust example](./example/rust).

## Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md) if you want to work on rumble itself.
