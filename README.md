# rumble

rumble is a combined ability and graphql builder built around [drizzle](https://orm.drizzle.team/docs/overview) and [pothos](https://pothos-graphql.dev/docs/plugins/drizzle), inspired by [CASL](https://casl.js.org/v6/en/). It takes much of the required configuration off your shoulders and makes creating a GraphQL (or event REST via [SOFA](https://the-guild.dev/graphql/sofa-api)) api very easy! Additionally it offers strong support for real time data via GraphQL subscriptions!

> Please note that drizzle hasn't reached a full stable release yet and, as shown in the warning [here](https://pothos-graphql.dev/docs/plugins/drizzle), this is not stable yet.

> Using rumble and reading these docs requires some basic knowledge about the above mentioned tools. If you feel stuck, please make sure to familiarize yourself with those first! Especially familiarity with pothos and its drizzle plugin are very helpful!

> rumble currently works best with postgres. Some features might not work with other databases.

> Comes with a fully TS based client to consume any GraphQL API. See the client docs at the end to learn about usage with rumble and independent usage with any GraphQL API.

## Getting started

The following example is an excerpt from the example setup you can find [here](./example). If you are interested in a real world app thats using rumble (and is still work in progress) please see [CHASE](https://github.com/DeutscheModelUnitedNations/munify-chase).

First, install rumble into your project:

```
bun add @m1212e/rumble graphql graphql-yoga drizzle-orm
npm i @m1212e/rumble graphql graphql-yoga drizzle-orm
```
then call the rumble creator:

```ts
import * as schema from "./db/schema";
import * as relations from "./db/relations";
import { rumble } from "@m1212e/rumble";

export const db = drizzle(
  "postgres://postgres:postgres@localhost:5432/postgres",
  { schema, relations },
);

const { abilityBuilder } = rumble({ db });
```
> If the creation of a drizzle instance with the schema definition seems unfamiliar to you, please see their excellent [getting started guide](https://orm.drizzle.team/docs/get-started)

The rumble creator returns some functions which you can use to implement your api. The concepts rumble uses are described in the following sections:

## Abilities

Abilities are the way you define who can do things in your app. You can imagine an ability as `a thing that is allowed`. Abilities can be very wide and applied in general or precisely and narrowly scoped to very specific conditions. You can create abilities with the `abilityBuilder` function returned from the rumble initiator. There are three kinds of abilities:

### Wildcard

Wildcard abilities allow everyone to do a thing. The `allow` call takes a single `action` or an array of `action` strings. You can customize the available actions when calling the rumble initializer.

```ts
// everyone can read posts
abilityBuilder.posts.allow("read");

// everyone can read and write posts
abilityBuilder.posts.allow(["read", "write"]);
```

### Condition Object

Condition object abilities allow a thing under a certain, fixed condition which does not change. **Note, that the object has the same type as a drizzle query call.**

```ts
// everyone can read published posts
abilityBuilder.posts.allow("read").when({
  where: { published: true },
});
```

### Condition Function

Condition functions are functions that return condition objects. They are called each time an evaluation takes place and can dynamically decide if something should be allowed or not. They receive the request context as a parameter to decide e.g. based on cookies or headers if something is allowed or not.

They run once per snapshot: again whenever a root field starts to resolve (a mutation after another, a subscription event, a live query refetching), so ids an async function loads stay current. Sibling root fields of one query share a run. A resolver that writes and then reads within the same root field calls `refreshAbilities(ctx.abilities)` in between.

```ts
// only the author can update posts
abilityBuilder.posts
  .allow(["update", "delete"])
  .when(({ userId }) => ({ where: { authorId: userId } }));

abilityBuilder.posts.allow("read").when(async ({ userId }) => ({
  where: { teamId: { in: await permissions.teamsOf(userId) } },
}));
```

> [!TIP]
> Every relation in a condition renders as an `exists` subquery, which gets expensive for the database to plan. Keep conditions flat where you can.
> E.g. compare a foreign key column instead of going through the relation: `{ authorId: userId }` instead of `{ author: { id: userId } }`, which adds a subquery just to compare an id the row already holds

### Application level filters

In some cases you can't implement all your checks via a database query filter. Say, for example, you want to query an external api which handles your authorization, before you return the data to the user. This can be done with application layer filters. They can be set very similar to abilities:

```ts
abilityBuilder.users.filter("read").by(({ context, entities }) => {
  // const allowed = await queryExternalAuthorizationService(context.user, entities);

  // we could filter the list to only return the entities the user is allowed to see
  // even mapping to prevent leakage of certain fields is possible
  return entities;
});
```
The default implementation helpers automatically respect and call the filters, if you set any. Filters work in addition to abilities. They run on the completed query, which in most cases has had an ability applied, hence abilities have higher priority than filters. If you need to apply a filter to a manually implemented object, please use the `applyFilters` config field as shown in the example project.

### Column masks and filter arguments

An ability may grant columns only on the rows its `where` matches. The other rows are returned without them:

```ts
abilityBuilder.users
  .allow("read")
  .when(({ userId }) => ({ where: { id: userId } })); // everything on the own row
abilityBuilder.users.allow("read").when({ columns: { id: true, name: true } }); // the rest on any other
```
Masking happens after the query ran, but a `where` or `orderBy` argument is applied by the database to the real values: `users(where: { email: { eq: "a@b.c" } })` would reveal whose email that is. The default helpers (`query`, `countQuery` and the generated relations) therefore restrict these arguments to what the caller may read:

- a condition on a column only matches rows which expose that column, on all other rows it is false (also inside `NOT`/`OR`)
- sorting by a column treats it as empty on rows which do not expose it
- a relation filter is restricted to the related rows the caller may read and requires the columns the relation joins on to be exposed on them
- a generated relation field lists only the related rows exposing the column it joins on, and resolves to nothing (`null` or an empty list) on a row whose own join column was masked

In your own resolvers, pass client arguments through `guardFilterInput(ctx.abilities, table, action, { where, orderBy })` before merging them. Filters you build yourself are not restricted.

### Applying abilities

As you might have noticed, abilities resolve around drizzle query filters. This means, that we can use them to query the database with filters applied that directly restrict what the user is allowed to see, update and retrieve.

```ts
schemaBuilder.queryFields((t) => {
  return {
    posts: t.drizzleField({
      type: [PostRef],
      resolve: async (query, root, args, ctx, info) => {
        return db.query.posts.findMany(
          // here we apply our filter (filter() is async, so remember to await it)
          query((await ctx.abilities.posts.filter("read")).query.many),
        );
      },
    }),
  };
});
```

> The `filter()` call returns an object with `query` and `sql` fields. Depending on if you are using the drizzle query or and SQL based API (like update or delete), you need to apply different filters. Same goes for the `query.many` and `query.single` fields.

#### Applying filters

Applying filters on objects is done automatically if you use the helpers. If you manually implement an object ref, you can use the `applyFilters` config field to ensure the filters run as expected:

```ts
const PostRef = schemaBuilder.drizzleObject("posts", {
	name: "Post",
	// apply the application level filters
	applyFilters: abilityBuilder._.registeredFilters({
    action: "read",
    table: "posts",
  }),
	fields: (t) => ({
...
```

## Context & Configuration

The `rumble` initiator offers various configuration options which you can pass. Most importantly, the `context` provider function which creates the request context that is passed to your abilities and resolvers.

```ts
rumble({
  db,
  context(request) {
    return {
      // here you could instead read some cookies or HTTP headers to retrieve an actual userId
      userId: 2,
    };
  },
});
```
> `rumble` offers more config options, use intellisense or take a look at [the rumble input type](lib/types/rumbleInput.ts) if you want to know more.

## Helpers

Rumble offers various helpers to make it easy and fast to implement your api. Ofcourse you can write your api by hand using the provided `schemaBuilder` from the rumble initiator, but since this might get repetitive, the provided helpers automate a lot of this work for you while also automatically applying the concepts of rumble directly into your api.

### whereArg

`whereArg` is a helper to implement query arguments for filtering the results of a query for certain results. In many cases you would implement arguments for a query with something as `matchUsername: t.arg.string()` which is supposed to restrict the query to users which have that username. The whereArg helper implements such a filter tailored to the specific entity which you then can directly pass on to the database query.

```ts
const WhereArgs = whereArg({
  table: "posts",
});

schemaBuilder.queryFields((t) => {
  return {
    postsFiltered: t.drizzleField({
      type: [PostRef],
      args: {
        // here we set our generated type as type for the where argument
        where: t.arg({ type: WhereArgs }),
      },
      resolve: async (query, root, args, ctx, info) => {
        return db.query.posts.findMany(
          query(
            // here we apply the ability filter
            (await ctx.abilities.users.filter("read"))
              // we can merge one time filters into the permission filter for this specific request
              .merge({ where: args.where }).query.many,
          ),
        );
      },
    }),
  };
});
```

### object

`object` is a helper to implement an object with relations. Don't worry about abilities, they are automatically applied. The helper returns the object reference which you can use in the rest of your api, for an example on how to use a type, see the above code snippet (`type: [PostRef],`).

```ts
const UserRef = object({
  table: "users",
});
```

### query

The `query` helper is even simpler. It implements a `findFirst` and `findMany` query for the specified entity named as singular and plural of the entities name.

```ts
query({
  table: "users",
});
```

### pubsub

In case you want to use subscriptions, `rumble` has got you covered! The rumble helpers all use the `smart subscriptions plugin` from `pothos`. The `pubsub` helper lets you easily hook into the subscription notification logic.

```ts
const { updated, created, removed } = pubsub({
  table: "users",
});
```
Now just call the functions whenever your application does the respective action and your subscriptions will get notified:

```ts
updateUsernameHandler() => {
  await db.updateTheUsername();
  // the pubsub function
  updated(user.id);
}
// or if creating
createUserHandler() => {
  await db.createTheUser();
  // the pubsub function
  created();
}
```
All `query` and `object` helper implementations will automatically update and work right out of the box, no additional config needed!

> The rumble initiator lets you configure the subscription notifiers in case you want to use an external service like redis for your pubsub notifications instead of the internal default one

### enum_

The `enum_` helper is a little different to the others, as it will get called internally automatically if another helpers like `object` or `arg` detects an enum field. In most cases you should be good without calling it manually but in case you would like to have a reference to an enum object, you can get it from this helper.

```ts
const enumRef = enum_({
  tsName: "moodEnum",
});
```
> The enum parameter allows other fields to be used to reference an enum. This is largely due to how this is used internally. Because of the way how drizzle handles enums, we are not able to provide type safety with enums. In case you actually need to use it, the above way is the recommended approach.

### Enable search

> Search is currently only supported in postgres!

rumble and its helpers offer out of the box search capabilities. You can activate this functionality by passing the `search` parameter to the `createRumble` function.

```ts
const rumble = createRumble({
  ...
  search: {
    enabled: true,
    threshold: 0.2, // optionally adjust this value to your needs
  },
});
```
This will add a search field to all list queries and many relations created by the rumble helper functions. E.g. if you have a `users` table with a `name` and `email` field, and use the `object` and `query` helpers to implement queries for this table, you will get a search argument like this:

```graphql
{
  users(limit: 10, search: { term: "alice" }) {
    id
    name
    email
    search_distance
  }
}
```
The argument is an input object per table, e.g. `UsersSearchInputArgument`, holding the `term` and optionally the `fields` to search (see below). Additionally, a search distance will be returned for each result if the search argument is used (null otherwise). The results are returned sorted by their distance with the best matching fields in the first place. The search will respect all text fields (IDs included) on the table, you always search for all text columns at once. Matches in multiple columns stack and therefore result in a better matching score. So if you search for "alice" and there is a user with the name "Alice" and an email "alice@example.com", the two matching columns will result in a better score than e.g. "al007@example.com"/"Alice".

> If you have abilities in place which prevent a caller from accessing certain columns, the search will not respect those columns to prevent leaking information.

#### Choosing the searched columns

By default every text column of a table is searched. A table's `object` can name the columns instead, or switch search off for the table:

```ts
object({
  table: "users",
  search: { columns: ["name", "email", "id"] },
});
object({ table: "files", search: false }); // no search argument for files
```

The setting applies wherever the table is searched: its list query and every many relation leading to it. Only the named columns count for the match and the search distance, so columns that never match (an address, a foreign key) no longer dilute the score. A named column the caller may not read on every row is still left out. Naming a column the table does not have, or one that is not a text or id column, throws when the object is created, as does giving two objects of the same table different settings. A table without any text or id column gets no search argument.

#### Narrowing the searched columns from the client

Without `fields` the search looks at every column the server selected. `fields` narrows it to some of them. Its type is an enum per table, e.g. `UsersSearchFieldEnum`, listing exactly the columns the server searches, so a client can only pick from those and the generated client types it as a union of their names:

```graphql
{
  users(search: { term: "alice" }) {
    id
  } # every column the server searches
  users(search: { term: "alice", fields: [email] }) {
    id
  } # only email
}
```

A document declaring a variable for it uses the table's input type, e.g. `$search: UsersSearchInputArgument`. Over REST the argument is passed as JSON, e.g. `?search={"term":"alice","fields":["email"]}`.

The server keeps the last word: a named column the caller may not read on every row is left out, and if nothing of the named fields is left (or `fields` is empty) the search finds no rows.

#### Pro tip: Indexing

In case your table grows large, it can be a good idea to create an index to increase performance. Under the hood, searching uses the [pg_trgm](https://www.postgresql.org/docs/current/pgtrgm.html#PGTRGM-INDEX) extension. To create indexes for our searchable columns, we can adjust our drizzle schema accordingly:

```ts
export const user = pgTable(
  "user",
  {
    id: text()
      .$defaultFn(() => nanoid())
      .primaryKey(),
    email: text().notNull().unique(),
    name: text().notNull(),
  },
  (table) => [
    index("user_id_trgm")
      .using("gin", sql`${table.id} gin_trgm_ops`)
      .concurrently(),
    index("user_email_trgm")
      .using("gin", sql`${table.email} gin_trgm_ops`)
      .concurrently(),
    index("user_name_trgm")
      .using("gin", sql`${table.name} gin_trgm_ops`)
      .concurrently(),
  ],
);
```
> When deciding to create indexes for faster searches, ensure that you create them for all text based columns that exist in your table. This includes `text`, `char`, `varchar` and so on. Unless the table's `object` names the searched columns, rumble searches all the text columns, so it is recommended to create indexes for all of them (or only for the named ones), otherwise the search might not be as fast as possible.

In case you never started rumble with the search mode activated and you want to create the indexes in your migration, please ensure that the `pg_trgm` extension is installed and enabled in your database. You can do this by running the following SQL command:

```sql
CREATE EXTENSION IF NOT EXISTS pg_trgm;
```
rumble does this automatically on startup if the search feature is enabled, nonetheless it is recommended to include the extension installation in your migration scripts to ensure that the extension is available when you create the indexes which rely on it.

**What this means for you**: After creating the migration files containing the indexes the first time with the `drizzle-kit generate` command (or your respective migration tool), add the above SQL statement before any index creation inside that generated migration file. This will ensure that the extension is installed and enabled before the indexes that rely on it are created.

Another important aspect to consider when using indexes is that the PostgreSQL instance should be properly configured for optimal performance (e.g. the drive type you use might have an impact). This includes tuning settings such as `random_page_cost` and `effective_io_concurrency`. Please see [this quick writeup on the topic](https://blog.frehi.be/2025/07/28/tuning-postgresql-performance-for-ssd). If not done properly, your indexes might not be used as expected rendering them useless.

Please also note that `GIST` indexes are also supported by `pg_trgm` but will oftentimes not be useable for the sorting since a lot of columns are accumulated in the query which causes the query planner to not use them. Feel free to experiment with different index types and configurations to find the best fit for your specific use case.

### and more...

See [the example file](./example/src/main.ts) or clone it and let intellisense guide you. Rumble offers various other helpers which might become handy!

## Running the server

In case you directly want to run a server from your rumble instance, you can do so by using the `createYoga` function. It returns a graphql `yoga` instance which can be used to provide a graphql api in [a multitude of ways](https://the-guild.dev/graphql/yoga-server/docs/integrations/z-other-environments).

```ts
import { createServer } from "node:http";
const server = createServer(createYoga());
server.listen(3000, () => {
  console.info("Visit http://localhost:3000/graphql");
});
```
> `createYoga` sends no CORS headers unless you pass `cors` (Yoga's own default would reflect any origin with credentials, which lets other websites use a visitor's cookie session). An API that browsers on other origins call needs `cors: { origin: ["https://app.example.org"], credentials: true }`.
>
> If you hit `Query depth limit of N exceeded` (or alias/directive/token limit) errors in production, pass `armorConfig` through to relax the [graphql-armor](https://github.com/Escape-Technologies/graphql-armor) defaults — e.g. `createYoga({ armorConfig: { maxDepth: { n: 20 } } })`. `armorConfig` is forwarded verbatim to `EnvelopArmorPlugin(...)` and is only applied when `enableApiDocs` is `false` (i.e. in production).

## MCP server for AI assistants (experimental)

> Behind a feature flag: pass `mcp: { enabled: true }` to `rumble(...)`. While it is off, `createMcp` throws. Needs the optional peer dependencies `@modelcontextprotocol/server` and `jose`.

`createMcp` serves an [MCP](https://modelcontextprotocol.io) endpoint over your API. An assistant (Claude, ChatGPT, an IDE agent) acts with the account of whoever connects it, with exactly that person's abilities, and sees only what your data policy lets through.

- **Sign-in**: OAuth 2.1 with your own OIDC provider. The endpoint is a protected resource (RFC 9728): clients find the provider in its metadata, the person signs in as themselves, every request carries a bearer token for the resource, checked against the provider's keys.
- **Core tools**: `whoami`, `graphql_schema` (the API, redacted fields marked) and `graphql_query` (one read-only query, checked and redacted).
- **Mutation tools**: a mutation whose field carries `extensions: mcpTool({ … })` becomes a tool; no other mutation is reachable. Arguments that could carry personal data are left out, free text only where declared (`textArguments`). Changes that reach people outside the team (`outward`) answer with a preview until called again with `confirm: true`.
- **App tools**: `toolsFor<Principal>().defineTool({ name, description, input, run })`, with `query` (checked and redacted) and `queryUnredacted` (to aggregate first) in their context.
- **Manual tools**: `manualTools(...)` gives `search_manual` and `read_manual` over your Markdown manual (sections at `##`/`###`, BM25 search, links into the app).
- **Scope** (optional): a tenant, a conference. Every tool but `whoami` and unscoped ones names it; you refuse scopes the caller may not work in (`assertAllowed`), build the GraphQL context for the scope (`graphqlContext`) and get every call for the scope's log (`onCall`).

### Data policy

`policy` decides per leaf field: `visible`, `aggregate` (counts of 1–4 read `<5`) or `redacted` (`[redacted]`, `null` stays `null`). Filtering, sorting or searching by a field that is not visible is refused before anything runs; a search may only look at columns the object shows as visible fields, so assistants name them in `search.fields` where others are hidden. Fields returning an interface or union need `__typename` in their selection: their entries are checked and redacted by the type they name. `classificationTable({ types, fallback })` builds the classification from a table: `fallback: "redacted"` fails closed, `fallback: "visible"` redacts only what is listed. `hiddenQueries` leaves root queries out entirely (those about the caller themselves, say). Without a policy everything is visible, which only suits APIs holding nothing about people.

### Use

```ts
import {
  classificationTable,
  dataPolicy,
  McpRefusal,
  manualTools,
  mcpTool,
  toolsFor,
} from "@m1212e/rumble/mcp";

const r = rumble({ db, schema, context, mcp: { enabled: true } });

// opt a mutation in
r.schemaBuilder.mutationField("renameRoom", (t) =>
  t.field({ /* … */ extensions: mcpTool({ textArguments: ["name"] }) }),
);

export const mcp = await r.createMcp<Principal>({
  name: "my-app",
  version: "1.0.0",
  instructions: "What the app is and how to work with it.",
  yoga, // optional: your createYoga(...) when it carries plugins of its own
  // the request event your context function receives, for this principal and scope
  graphqlContext: ({ request, principal, scopeId }) => ({
    request,
    locals: { mcp: { ...principal, scopeId } },
  }),
  auth: {
    discoveryUrl: "https://auth.example.org/.well-known/openid-configuration",
    resource: process.env.MCP_RESOURCE, // https://app.example.org/mcp; undefined switches it off (404)
    resourceName: "My App",
    principalOf: (payload) => ({ userId: payload.sub }),
  },
  whoami: async (principal) => ({ tenants: await reachable(principal) }),
  scope: {
    argument: "tenantId",
    description: "The tenant (see whoami).",
    assertAllowed: async ({ principal, scopeId }) => {
      if (!(await mayUse(principal, scopeId)))
        throw new McpRefusal("Not available.");
    },
  },
  policy: dataPolicy({
    classify: classificationTable({ types, fallback: "redacted" }).classify,
    hiddenQueries: ["me"],
  }),
  tools: [
    ...myTools,
    ...manualTools({
      appName: "My App",
      locales: ["en"],
      defaultLocale: "en",
      indexOf,
    }),
  ],
  onCall: (record) => db.insert(mcpLog).values(record),
  reportError: (message, error) => logger.error({ error }, message),
});
```

Routes: `POST`/`GET`/`DELETE` on the endpoint → `mcp.handle(request)`, `OPTIONS` → `mcp.preflight()`, `/.well-known/oauth-protected-resource/[...path]` → `mcp.protectedResourceMetadata(path)`, `/.well-known/oauth-authorization-server` → `mcp.authorizationServerMetadata()`. Your session handling must let `mcp.path` through: it carries bearer tokens of its own.

Your context function has to give the principal exactly their rights, confined to the scope: rules see the scope and grant nothing beyond it. That part stays in your app, rumble cannot know your abilities.

## Usage & client generation

You can use the GraphQL api with any client you like. However, rumble provides a generation api which can output a TypeScript client from a rumble instance. To perform a generation, use the exported function from your rumble instance like this:

```ts

const {	clientCreator } = rumble(...);

await clientCreator({
  // where should the client files be generated to
	outputPath: "./example/src/generated-client",
  // where will the client be able to reach your api
	apiUrl: "http://localhost:3000/graphql",

  // in case you do not want to specify a url yourself
  // or you would like to perform some customization
  // to the underlying urql client, you can set

  // useExternalUrqlClient: "../client"

  // to point to your custom client
});
```
> The client uses [urql](https://nearform.com/open-source/urql/docs/basics/core/) under the hood. If you would like more info on how the internals work, please see their docs.

This way of generating code is especially helpful in monorepos, where it is convenient to output client code when running the server during development. If you do not use a monorepo and want to decouple the generation process, see below.

> The generated client contains metadata about the schema to function properly. Depending on the project and schema, this might be quite large and will increase bundle size. Additionally, this can provide sensitive information about the structure of your system. If you are concerned about this, it is recommended to use a different client.

An example usage might look like this:

```ts
import { client } from "./generated-client/client";

const users = client.liveQuery.users({
  id: true,
  name: true,
});

users.subscribe((s) => s?.at(0));
```
Notice how the client offers `liveQuery` in addition to the traditional `query`, `mutation` and `subscription` operations. The live query is a hybrid query and subscription which basically performs a regular query and then checks if there is a subscription available with the same name (as it is the case when using the rumble query implementation helpers). In case there is one present, it will also subscribe. If no subscription with the same name can be found, it will perform a regular query.

If you would like to ensure that there is data present before subscribing to updates, you can await the result:

```ts
// this waits for the first value to arrive
const users = await client.liveQuery.users({
  id: true,
  name: true,
});

// this will guaranteed to have a value set
users.subscribe((s) => s?.at(0));

// you can directly access the values of an awaited result
console.log(users.firstName);
```

`subscribe` answers the function that ends the subscription, which also carries it as `unsubscribe`, so both `stop()` and `stop.unsubscribe()` work. A live query keeps its last data when an update fails; to hear about such failures, pass `onError` to `makeLiveQuery` (or `makeQuery`) when you build the client yourself. With `autoIncludeIdField`, the generated client adds the id field to every selection of a type that has one, and the result types include it without it being selected.

> As of `v0.16.12` the client has special support for the svelte reactive state system (runes). If you run a live query which deploys a subscription inside a svelte effect context, you will get reactivity without subscribing to anything right out of the box. Please see [here](https://github.com/DeutscheModelUnitedNations/munify-chase/blob/f70c4484a92551b564c70603ebfd48d5b8cac637/src/lib/api/customClient.ts#L12) and [here](https://github.com/DeutscheModelUnitedNations/munify-chase/blob/f70c4484a92551b564c70603ebfd48d5b8cac637/src/routes/app/(launcher)/%2Bpage.svelte#L9C9-L9C23) for real world examples.
### Alternative decoupled client generation

As an alternative to use the client generator with a fully instanciated rumble instance, you can also import the `generateFromSchema` function from rumble and pass it a standard `GraphQLSchema` object to generate the client:

```ts
import { generateFromSchema } from "@m1212e/rumble/client/generate";

await generateFromSchema({
  // a schema object: https://github.com/graphql/graphql-js/blob/60ae6c48b9c78332bf3d6036e7d931a3617d0674/src/type/schema.ts#L130
	schema: yourGraphQLSchemaObject
	outputPath: "./generated";
}) 
```
This might become handy in separate code bases for api and client.
