# rumble

rumble turns your [Drizzle](https://orm.drizzle.team) schema into a GraphQL, REST and
MCP API with abilities (inspired by [CASL](https://casl.js.org)): you say who may read
and write which rows and columns, rumble applies it to every query, nested relations,
subscriptions and writes included. It comes with a typed client generator, and
every query can be subscribed to for updates.

One engine, written in Rust on [Toasty](https://github.com/tokio-rs/toasty),
serves rumble for TypeScript (compiled to wasm) and for Rust. It builds the
GraphQL schema, resolves abilities, runs every query and speaks HTTP, SSE,
WebSockets and REST. Hosts supply the database driver, the request context
and their own resolvers. Postgres only.

```sh
bun add @m1212e/rumble drizzle-orm@1.0.0-rc.6 graphql
npm i @m1212e/rumble drizzle-orm@1.0.0-rc.6 graphql
```

Drizzle is named with its version, as rumble needs the release candidate and
package managers would install the older stable one.

Commented example projects are in [example/typescript](./example/typescript)
and [example/rust](./example/rust).

Reads go out as **one SQL statement** per root field: the engine compiles
the whole GraphQL selection, nested relations included, into a single
Postgres query (correlated subqueries with `jsonb_agg`, like Drizzle's
relational queries). Ability filters, column masks (`CASE WHEN`), limits
and ordering all run inside that statement, and one JSON string crosses the
wasm boundary. Toasty keeps the schema, the writes and your own queries.
What one statement can't do (an application filter on a table between two
others) is read with one query per relation level and records a
`rumble.plan.fallback` span. A rule that can't be written as SQL is an error,
when the API is built if the rule is known then.

| Path                       | What it is                                                                                     |
| -------------------------- | ---------------------------------------------------------------------------------------------- |
| `lib/crates/rumble-core`   | The engine: abilities, reads and writes, the schema and the transports                         |
| `lib/crates/rumble`        | The Rust API (crate `rumble-rs`, imported as `rumble`): typed setup and fields, axum and tower |
| `lib/crates/rumble-derive` | The derives of the Rust API                                                                    |
| `lib/crates/rumble-wasm`   | The engine for JavaScript: wasm bindings, a Toasty driver on top of a JS database client       |
| `lib/ts`                   | The TypeScript package (`@m1212e/rumble`) on top of the wasm build                             |
| `example`                  | An example project each in TypeScript (`example/typescript`) and Rust (`example/rust`)         |

## TypeScript

Next to the packages above, this server needs `pg`, `crossws` and `srvx`. Start it
with `NODE_ENV=development` to get GraphiQL at `/graphql`.

```ts
import { drizzle } from "drizzle-orm/node-postgres";
import { serve } from "crossws/server";
import { rumble } from "@m1212e/rumble";

const db = drizzle({ client: pool, relations });
const r = await rumble({
  db,
  context: async (request) => ({ userId: await userFrom(request) }),
  rest: true, // QUERY or GET /api/users, GET /api/user/{id}
});

r.abilities.users.allow("read");
r.abilities.users
  .allow("update")
  .when(({ context }) => ({ where: { id: context.userId } }));
r.abilities.posts.allow("read").when(({ context }) => ({
  where: { OR: [{ published: true }, { ownerId: context.userId }] }, // drizzle's filter object
  columns: ["id", "title", "ownerId"],
}));
r.abilities.posts.filter("read").by(({ entities }) => entities); // app level checks, see below

const User = r.implementObject({
  table: "users",
  // own fields: args and result typed from `type`, `nullable` and `args`
  fields: (t) => ({
    fullName: t.field({
      type: "String",
      resolve: ({ parent: u }) => `${u.firstName} ${u.lastName}`,
    }),
  }),
});
r.implementObject({ table: "posts" });
r.implementQuery({ table: "users" }); // users, user(id), and their twins: subscription { users }
r.implementCount({ table: "posts", isAllowed: () => true }); // counts what `filter` drops, too
r.mutationField("rename", {
  type: User,
  args: { id: "String", name: "String" },
  // one named parameter: parent, args, context and the request tools;
  // `guarded` reads and writes through the caller's abilities
  // (updateOne: NOT_FOUND when the caller can't update that user)
  resolve: ({ args, guarded }) =>
    guarded.users.updateOne({
      where: { id: args.id }, // drizzle's filter object
      set: { firstName: args.name },
    }),
});

// GraphQL (GET/POST), SSE and WebSocket subscriptions, GraphiQL, REST
serve({ port: 3000, fetch: r.handle, websocket: r.websocketHooks });
```

- **Rows are Drizzle's.** `parent`, `guarded` and ability filters give the values
  your schema's types promise: a `Date` for a timestamp, a bigint, the text of a
  numeric, whatever a custom type's `fromDriver` returns. Inserts, updates and
  filters take the same values, and the API keeps its own scalars: clients
  read a `bytea` as base64 text and filter by it.
- **Deleting is up to your foreign keys.** `guarded.<table>.delete` deletes the
  matching rows of that table; `on delete` in the database decides about the
  rows that refer to them. A mutation can answer with the row it deleted if it
  deletes it this way (`return guarded.posts.deleteOne({ where: { id } })`).
  Returned rows are read again under the caller's rules, so one your own Drizzle
  query deleted is "Not allowed to read this": rumble never saw it.
- **`guarded` or Drizzle.** `guarded.<table>` checks the caller's abilities and
  tells subscriptions of its writes: use it wherever it can express what you
  need. For joins, aggregates and the like use your own Drizzle instance, which
  checks nothing by itself: `await guarded.posts.sql("read")` is the
  caller's ability as a Drizzle condition: `where: { RAW: canRead }` in
  relational queries, `.where(canRead())` in selects (rows only; column
  masks and application filters stay with the engine).
  `transaction(async ({ guarded, tx }) => ...)` runs guarded reads and writes
  and your Drizzle queries (on `tx`) in one transaction (node-postgres); a throw
  rolls back, and subscriptions hear of the writes after commit. In the callback,
  write with the `guarded` it gets: the resolver's own would wait for a connection,
  or for a row the transaction locks, so its writes are refused there (its reads
  see what is committed).

  ```ts
  r.mutationField("publish", {
    type: Post,
    args: { id: "ID" },
    resolve: ({ args: { id }, context, transaction }) =>
      transaction(async ({ guarded, tx }) => {
        const post = await guarded.posts.updateOne({ where: { id }, set: { published: true } });
        await tx.insert(auditLog).values({ postId: id, by: context.userId });
        return post;
      }),
  });
  ```
- **Client generation.** `await r.clientCreator({ outputPath: "./src/generated", apiUrl })`
  writes a typed urql client (`client.query`,
  `subscribe`, `mutate`, graphcache), importing its runtime from
  `@m1212e/rumble/client`. Your editor shows the descriptions from the
  schema. Run it in development, e.g. on server start.
- **Query subscriptions.** The list and the single query of a table have a
  subscription twin of the same name (`subscription { posts { ... } }`) that
  sends the result right away and again when it may have changed. Counts and
  your own query fields have none. Writes carry the keys of their
  rows: such a subscription runs again when it holds one of them, when a new or
  updated row passes its list filter (asked of Postgres with the row's key),
  or when the row can join a relation it reads. rumble's own writes announce
  themselves; after raw SQL call `r.updated("posts", [id])`,
  `r.inserted(...)`, `r.deleted(...)`, or `r.changed("posts")` when you
  don't know the rows. Rows that a foreign key deletes along are found by
  themselves, and what you announce in a `transaction` is announced again after
  the commit. Each instance decides for its own subscriptions, so
  with several instances pass `pubsub: postgresPubSub(pool)` or
  `redisPubSub({ publisher, subscriber })`. When Postgres drops the
  connection, rumble listens again and re-runs the subscriptions once. A publish
  that fails is made up for once the broker is back.
- **Subscription fields:** `r.subscriptionField("ticker", { type, args, subscribe: async function* ({ args, context, db, signal }) {...} })`
  streams your own events; object types are read through the caller's
  abilities at every event.
- **Nothing outlives its client:** stopped subscriptions free everything
  (a subscription field's `signal` aborts and its generator returns), an
  iterator from `r.subscribe` that nobody reads any more is collected and
  stopped, and `maxSubscriptionLifetimeSeconds` ends every subscription
  after that long with the error code `SUBSCRIPTION_EXPIRED`, so clients
  resubscribe. `r.activeSubscriptions()` counts what runs. `r.close()` ends the
  webhooks and stops listening to the pubsub: call it before you close its connections.
- **Scaling query subscriptions:** equal ones (same query and variables,
  callers whose abilities resolve the same, no custom code reading the
  context) share one run per change (`multiplexSubscriptions`, default on;
  `r.sharedSubscriptionGroups()` counts the groups). With a `Driver` of your
  own each has its own runs, in its `AsyncLocalStorage` context, as the driver
  may pick another database for each. Changes arriving
  within `subscriptionDebounceMs` (default 100) cause one run, with one
  Postgres probe for all rows that may enter a list. Changes made while a
  pubsub publish is under way go out together, merged per table. NOTIFY
  is fine for a few instances; prefer Redis for many instances or heavy
  write traffic.
- **Writes from elsewhere** (experimental): `changeFeed: true` (or
  `{ slot, intervalMs, schema }`) follows writes made outside rumble
  through Postgres logical decoding (needs `wal_level = logical`; drop the
  slot when you turn it off). Changes that can't be read are skipped, and
  all query subscriptions run again.
- **Context that follows the caller:** query subscriptions and subscription
  fields build the context again (and re-resolve abilities) before each run,
  so revoked rights apply at the next change and a context that throws ends
  the subscription. Whether a new row enters a list is still asked with the rights
  of the last run: after granting some, call `r.changed("posts")`. Webhooks and MCP's `subscriptions/listen` do so from the
  request that started them, so a webhook ends once that request's token
  expires: start webhooks with a long-lived key.
- **Search:** with `search: true` in `rumble()`, list queries and relations take `search: { term, fields }` and
  answer the closest matches first, through Postgres' `pg_trgm`. rumble
  installs the extension into the `public` schema at the start if it is missing, or logs a warning
  if it lacks the privilege to do so. Pick a type's columns with `search: { columns }` in `implementObject`,
  or turn it off there with `search: false`. A term has at most 1000
  characters. A search reads the whole table unless every column it looks at has a trigram index
  (`create index on posts using gin (title gin_trgm_ops)`), and the log warns of those without.
- **List limits:** a list has at most 100 rows, also one within other rows, and whatever
  `limit` a client asks for; `defaultLimit` in `rumble()` sets another number. The `limit` of a rule
  takes its place, larger or smaller, and `limit: null` lifts it (Rust:
  `Grant::all().limit(500)`, `.unlimited()`). With several rules the largest counts.
  `guarded.<table>.findMany` stops at the default as well, unless you pass a larger
  `limit`. Counts and writes see every row.
- **Slow reads:** `limits.queryTimeoutMs` ends a read in Postgres as well, also those of
  mutations and subscriptions, so it gives its connection back. Another connection
  besides the pool cancels it. With a single `Client` or a driver of your own that doesn't happen:
  set `statement_timeout` there. Reads in a transaction last as long as you let them.
- **App level filters:** `abilities.posts.filter("read").by(...)` runs once per list, on the
  rows the database returned for it. So a page gets shorter by the rows it drops, or even
  empty, while more may follow: clients page on by `offset`, not by how many rows came back.
  `findFirst` finds nothing when the filter drops the first match. Counts don't ask the filter
  and include the rows it drops, so `implementCount` for such a table needs `isAllowed`,
  which decides who may count. A client's filter through a relation reads all matching related
  rows first, as only the filter knows which of them it may find. Use `allow`
  conditions where the database can decide, and filters for
  the rest. With several filters, a row has to pass all of them. A filter for an
  action that no `allow` of its table names, or one without `by`, is refused.
- **Guarded writes** lock the rows they change: of two callers who want the same
  row, the second one waits and then finds it as the first one left it. In a
  transaction, await a guarded write before you start another statement or read:
  one that runs beside it sees what a refused write takes back, or is taken back
  with it. Guarded writes need transactions, so pass a `Pool`; over a single
  `Client` they are refused. Transactions leave one connection of the pool free for
  rules and filters that ask the database. The `where` of an update or delete has to say
  something: an empty or `undefined` part is an error, `Filter.always()` stands for every row.
  An update that changes a row so that no ability allows it any more is rolled back as well
  (`FORBIDDEN`), as when only drafts may be changed and it publishes one. A warning in the
  log says which ability it was, and which of its conditions.
- **Writes of many rows:** `update` and `delete` load the rows to answer with them. With
  `returning: false` (Rust: `update_count`, `delete_count`) they answer with the number of rows,
  and Postgres checks them in one statement. The rows are still loaded for app level filters,
  for columns the caller may set on some rows only, and for rules that read the updated table
  again. Subscriptions then hear of any row of the table. A write that loads more than 10,000
  rows is a warning in the log.
- **Waiting writes:** a guarded write or a `transaction` waits at most 10 s for a free transaction,
  and as long for each row somebody else has locked (`limits.writeWaitMs`, `null` for no limit).
  Then it fails with `TIMEOUT` and nothing of it is written. In a `transaction` that also holds
  for your own statements, which fail with the error of Postgres. Writes that run are not cut, but
  a transaction that stays open for longer is a warning in the log.
  That can't work in a pool of one, so give it two connections or more. Statements
  of your own that wait for a locked row can take the free one, too, and then all
  wait for each other. With a `connectionTimeoutMillis` on the pool, the filter's
  query fails instead, and the write is rolled back.
- **Reads go together:** equal reads that arrive at the same moment share their answer, and those
  that differ only in their values become one statement. This holds for queries, for
  subscriptions, and for `guarded.<table>.findMany` and `findFirst`: a field that reads
  for each row of a list sends one statement, not one per row. Reads in a
  `transaction` stay apart, and one that fails doesn't fail the others. Each part can be turned off:
  `sharedReads: { hostReads: false }` leaves out the reads of your resolvers,
  `{ mergeParameters: false }` merges only equal ones, and `sharedReads: false` sends each on its own.
  In traces, a statement that several operations share is a span of one of them.
- **Filters through several relations:** Postgres takes a filter with an `OR`
  over relations for far more expensive than it is, and may spend seconds
  compiling it (JIT). So rumble asks for the rows of one relation once, and runs what is still
  heavy in a short transaction of its own, without JIT and with
  `limits.queryTimeoutMs` as its `statement_timeout`. That takes three more round trips,
  and your pool needs no settings. An `AND`
  over many relations has another problem: Postgres looks for the best order of all
  its joins, for minutes with 100 of them. So it gets ten to join, and the rest as
  subqueries (`EXISTS (...) IS TRUE`). Both bounds are options: `limits.maxJitSubqueries`
  and `limits.maxFilterJoins`. In a
  transaction, only JIT goes off, until the transaction ends. Over a single `Client`, and
  for your own queries with `guarded.posts.sql(...)`, turn it off yourself:
  `new Pool({ options: "-c jit=off" })`.
- **Tables without rules are blocked:** when the schema is built, rumble warns for each table
  of the API that no rule allows to read (through `logger`, or else the console; `tracing::warn!` in Rust).
- **Relations need indexes:** related rows are looked up for each row of a list, and Postgres makes
  no index for a foreign key by itself. After the schema is built, rumble asks the database
  once and warns of each table that has none for a relation of the API, or that lacks a trigram
  index for a column it searches. `missingIndexWarnings: false`
  turns that off, e.g. for tables that stay small.
- **Mistakes grant nothing:** `allow(...)` without `when`, or a rule that answers `"allow"`,
  grants every row; one that answers `undefined` or `null` grants none. A rule that may have
  lost its restriction is refused: an empty one (`{}`, `{ where: {} }`, as in
  `userId ? { where: { userId } } : {}`), one with an `undefined` part or value, `isNull: false`,
  `and(undefined)`, a promise, and keys or columns rumble doesn't know. `EmptyFilter` leaves
  out one condition of several. The types report most of this while you write; rumble checks fixed
  rules when you write them and functions on each request, where the error goes to your log and
  the client reads nothing about it.
- **Rules add up:** several `allow(...).when(...)` for one action grant the rows
  of each. Next to an `allow` without `when` they would have no effect, so
  rumble refuses that combination when it builds the schema.
- **Keys:** every table needs a primary key.
- **Times:** clients see milliseconds while Postgres keeps microseconds, so
  their filters compare by the millisecond: `eq` finds the row a time was read
  from, and `gt` doesn't return it again. A time they send with microseconds is
  compared exactly. A key with a time works the same way, and is an error when
  it fits several rows. Two rows of one millisecond look the same to clients;
  `precision: 3` lets the database refuse a second one. Lists of times are
  compared exactly, and so is what your code passes to `guarded` and rules:
  a `Date` holds milliseconds only, so declare columns you compare for
  equality with `precision: 3`.
- **Names:** types and fields are called like your tables and columns. Two of
  one name are refused when the schema is built: pick another with `refName`,
  `listName` or `singleName`. A database enum with values GraphQL can't write
  (`in-progress`) becomes a scalar, whose values stay as they are.
- **Relations `through` a third table** need rules for both tables: a related
  row shows if the caller may read it and a row of the table between that leads
  to it. Rules and `guarded` conditions that follow the relation see all rows
  between. `r.changed` with the table between updates live queries.
- **Relations to one row** are nullable, as the row may be hidden from the
  caller. Drizzle's `optional: false` promises that it never is.
- **HTTP:** `r.handle` is a fetch handler (`Request` in, `Response` out).
  [srvx](https://srvx.h3.dev) serves it on Node and other runtimes:
  `serve({ fetch: r.handle })`. In Express, mount it before body parsers:
  `app.use(toNodeHandler(r.handle))`, from `srvx/node`.
- **WebSockets** (`graphql-transport-ws`): `r.websocketHooks` are hooks for
  [crossws](https://crossws.h3.dev), which serves them next to HTTP:
  `serve({ fetch: r.handle, websocket: r.websocketHooks })` from
  `crossws/server` (install `crossws` and `srvx`). For a server you already
  have, pass the hooks to one of crossws' adapters. The context gets the
  client's `connectionParams`.
- **REST** (`rest: true` or `rest: { basePath, relationDepth, webhooks }`):
  one route per root field, in SOFA's shape. Queries answer `QUERY` with
  the arguments as a JSON body (and `GET` with a query string). Mutations
  answer `POST`, or the verb their name starts with: `deleteBook(id: ID!)`
  is `DELETE /api/deleteBook/{id}`, likewise `put`, `patch`, `post`.
  A query and a mutation of one name share the path.
  Related rows come as their key (`"author": { "id": "a1" }`) after
  `relationDepth` levels in full (default 0). What the caller can't read of a
  row is `null`, or left out if the column is `NOT NULL`; in GraphQL, where
  clients choose the fields, the latter is an error. The same goes for MCP
  and webhooks. OpenAPI 3.2 comes from `r.openapi()`
  and, with `apiDocs`, from `/api/openapi.json`. It is grouped by
  entity (one tag per object type, described by its docs; counts and other
  scalar fields join the query their name starts with). With `apiDocs`
  (development by default, like GraphiQL) `GET /api` in a browser serves a
  [Scalar](https://scalar.com) explorer.
- **Webhooks** (`rest: { webhooks: true }` or options): subscriptions delivered
  to a URL. `POST /api/webhook` with `{ subscription, variables, url }` answers
  `{ id, secret }`; whoever has the id stops it with
  `DELETE /api/webhook/{id}`, twice is fine. To change one, start another.
  - _Messages_ have the shape of
    [Apollo's callback protocol](https://www.apollographql.com/docs/graphos/routing/operations/subscriptions/callback-protocol):
    `{ kind: "subscription", action: "next", id, payload }` with each result,
    then `{ kind, action: "complete", id, errors? }`. `errors` say what went
    wrong, if anything, with a code: `SUBSCRIPTION_FAILED`,
    `MAX_LIFETIME_REACHED`, `DELIVERY_FAILED`, `TOO_MANY_EVENTS` or
    `SERVER_SHUTDOWN`. A `verifier` given at the start comes back with each.
  - _Signed_ as [Standard Webhooks](https://www.standardwebhooks.com) says, with
    the `secret` of the answer or one you give at the start. Targets verify
    them with that project's libraries and should refuse what doesn't pass.
  - _Tries:_ a target has 30 seconds to answer with a 2xx. Otherwise the message
    comes again after 1, 5, 15, 30 and 60 seconds (`retryWaitsSeconds`), then the
    subscription ends. One message can arrive twice, with the same
    `webhook-id`. Meanwhile only the newest result of a query waits, or up to
    100 events of your own subscription fields. `404` and `410` end the
    subscription at once.
  - _Targets:_ the URL comes from the caller, so only `https` URLs that lead to
    public addresses are taken, checked at the start and before each message.
    `allowAnyTarget` lifts that (on in development), and `verifyTargets` asks a
    target first whether it knows the secret. A name can lead elsewhere between
    the check and the message (DNS rebinding): where that matters, send
    through a proxy that refuses private addresses with `send(url, body, headers)`.
    Runtimes without `node:dns` can't look names up and refuse them.
  - _Instances:_ a subscription lives in the memory of the instance that
    started it and ends with it. Call `await r.close()` when the server shuts down
    (Rust, too), so that targets hear of it and callers can start again.
    Stopping one that runs on another instance needs a shared `pubsub`.
    Each instance runs at most `maxActive` (default 1000), more get a 429;
    `maxSubscriptionWebhookLifetimeSeconds` ends each after a while.
- **Docs UIs without CDNs:** GraphiQL and the API reference come with
  rumble (their npm packages, pinned in `package.json`) and load their files
  from `<page>/_assets/`, with Scalar's telemetry, proxy and web fonts off.
  Rust compiles them in (feature `ui`, on by default, about 2 MB); the TS
  package reads them from its files on Node, Bun and Deno, so the wasm
  stays small. Edge runtimes serve the OpenAPI JSON (with `apiDocs`) but not
  the pages.
- **Status codes:** errors carry a code that REST and MCP answer with:
  `NOT_FOUND` 404 (a single row that isn't there or isn't visible),
  `FORBIDDEN` 403 (denied writes), `UNAUTHENTICATED` 401, `BAD_REQUEST`
  400, `CONFLICT` 409, `TIMEOUT` 504. From resolvers, throw
  `new RumbleError("Admins only.", { code: "FORBIDDEN" })` or a class that
  extends `RumbleError` (Rust: `Error::forbidden(...)`, `Error::not_found`, or
  any code with `Error::new(...).with_code(ErrorCode::Timeout)`). A `context`
  that throws a `RumbleError` answers 401 unless it has another code; any
  other error is 500.
- **Broken constraints:** a `guarded` write that a constraint of the database refuses
  tells the client why. `CONFLICT`: a unique value is taken, or other rows still refer
  to the row to delete. `BAD_REQUEST`: the row refers to one that doesn't exist, lacks a
  value, or fails a `check`. `extensions.columns` names the columns, as far as the caller
  may read or write them. What Postgres said is the error's `cause` (Rust: `source()`), which
  only your code sees. A conflict tells callers that a row exists, even one they can't read:
  catch it where that is a secret, as with the e-mail addresses of a sign-up. Statements of
  your own stay "Unexpected error."; throw `new RumbleError("...", { code: "CONFLICT" })`
  for those.
- **MCP for AI agents** (`mcp: true` or `mcp: { path, mutations, relationDepth, instructions }`):
  `/mcp` speaks the Model Context Protocol over Streamable HTTP (2026-07-28 and
  the `initialize` based versions). Every query is a tool; mutations one by
  one with `mcp: true` on the mutation field, or all with `mutations: true`
  (`<name>Mutation` when a query has the name already)
  (marked with `destructiveHint`, so clients can ask the user first). Calls run through the caller's abilities, with the
  context built as for any request (`extra.mcp` is `true`). Single-row
  queries are resources (`rumble://post/{id}`, `resources/read`), and
  `subscriptions/listen` (2026-07-28) with `resourceSubscriptions` streams
  `notifications/resources/updated` as server-sent events whenever a
  subscribed row changes, through query subscriptions and the caller's abilities.
  `oauth: { resource, authorizationServers }` makes the endpoint an OAuth
  protected resource (RFC 9728 metadata at
  `/.well-known/oauth-protected-resource/mcp`, 401 with `WWW-Authenticate`
  without a token or when `context` throws an unauthenticated error); the
  context function checks the token. `onMcpCall(call, ctx)` sees every tool
  call (`tool`, `arguments`, and `error` if it failed) for an
  audit log.
- **Privacy from AI:** `r.abilities.users.hideFromAI(["email", "iban"])`
  hides columns from AI callers on every row, whatever their rules grant;
  `hideFromAI()` without columns hides the table. Callers over MCP are AI
  callers, and `isAI: (ctx) => ctx.agent` marks others (an agent's token on
  GraphQL). MCP offers no tools, fields or arguments for what is hidden, and AI callers
  can't filter or sort by a hidden column. Your own code gets the same
  answer: resolvers, rules, filters and `isAllowed` have `isAI` among their
  parameters, as in `.when(({ context, isAI }) => ...)`. In Rust that is
  `r.is_ai()`, `FilterArgs::is_ai` and a second argument of the closure,
  `.when(|me: &Me, is_ai: bool| ...)`.
- **Own types:** `r.enumType("Mood", { values: ["HAPPY", "SAD"] })`,
  `r.inputType("PointInput", { fields, validate })`
  and `r.objectType("Point", { fields })` return their name as a typed
  string: use it in `args` and `type` (`[Mood]` for a list), and the
  resolver's arguments are typed from it.
- **Scalars belong to the schema.** State once that a column is an email
  address, and the API knows it: its type is `EmailAddress`, and filters and
  writes check and normalize their values. `emailAddress()`, `phoneNumber()`
  and `personName()` are Drizzle columns; `scalar(name, { parse, serialize })`
  makes scalars of your own, for columns, `args` and `type`:

  ```ts
  export const Slug = scalar("Slug", { parse: (v) => String(v).toLowerCase() });
  export const Euros = scalar("Euros", {
    parse: (v) => Math.round(Number(v) * 100), // cents in the database and in your code
    serialize: (cents) => cents / 100,
    jsonSchema: { type: "number" }, // what clients see, see below
  });

  export const users = pgTable("users", {
    id: text().primaryKey(),
    email: emailAddress().notNull(),
    slug: Slug.column(),
    balance: Euros.column({ sqlType: "integer" }).notNull(),
  });

  r.queryField("isFree", { type: "Boolean", args: { slug: Slug }, resolve });
  ```

  The descriptions of REST and MCP and the generated client take a scalar's
  type from its `jsonSchema`, or else from its column. If it has no column, or
  `serialize` converts it, they allow any JSON (`unknown` in the client, as are
  objects).

  The columns are `text` unless `sqlType` says otherwise, so turning a `text()`
  into one needs no migration. Your own Drizzle queries check their values as
  well: `eq(users.email, "nope")` throws. What the database or a resolver
  returns is converted by `serialize` and not checked, so an old invalid value
  doesn't fail the list it is in. `like`, sorting, `search` and your rules work
  on the stored values. Primary and foreign keys stay an `ID`.
- **Types are typed and required.** `type` and `args` take the built-in
  scalars (`"String"`, `"Int"`, `"ID"`, `"DateTime"`, …), the types above
  and object refs, nothing else. Everything is required (`String!`) unless
  marked `nullable`: `{ type: "String", nullable: true, resolve }` for a
  field, `args: { limit: { type: "Int", nullable: true } }` for an
  optional argument. `["Int"]` is `[Int!]!`; `[{ type: "Int", nullable: true }]`
  allows null items.
- **Built-in scalars:** `EmailAddress`, `PhoneNumber` (E.164, real
  per-country rules), `PersonName`, `Address` and the validated
  `AddressInput`, in the engine for both languages. `normalizeEmailAddress`,
  `normalizePhoneNumber`, `normalizePersonName` and `parseAddressInput`
  run the same checks on values from elsewhere (OIDC claims). In Rust the first
  three are types, `rumble::EmailAddress` and so on. `BigInt`
  values beyond `Number.MAX_SAFE_INTEGER` are sent as text, so that no client
  rounds them, and arguments may arrive as numbers or text. Rust resolvers get the whole 64 bit
  range, TypeScript ones a `number`, so larger values than
  `Number.MAX_SAFE_INTEGER` are refused there. Filters take any size.
  `Decimal` is a `numeric` as text with every digit it has (`"19.90"`), as
  Drizzle reads it. Arguments also take numbers. Give a column that clients
  calculate with `mode: "number"`, and it is a `Float` that may be rounded;
  with `mode: "bigint"` it is a `BigInt`.
- **Tracing and logs:** the engine reports its work as `tracing` spans with
  OpenTelemetry's names: operations (`graphql.execute`, `graphql.subscribe`,
  one `graphql.subscribe.event` per result), ability checks, app filters,
  every SQL statement (`db.query`, named `SELECT`/`INSERT`/..., with
  `db.query.text`), MCP requests (`tools/call user`), pubsub
  publish/receive, webhook deliveries and change feed reads. In TS,
  `otel: { tracer }` maps them to OpenTelemetry and `logger: { logger: pino() }`
  logs operations. The variables of a request may hold passwords and personal
  data, so both leave them out unless `NODE_ENV === "development"` or you set
  `includeVariables`: `true`, or a function that redacts them. In Rust they go
  to your `tracing` subscriber (with `tracing-opentelemetry` to
  OpenTelemetry), with variables if `TelemetryConfig` says so, and operation
  spans become children of your HTTP request span.
- **One source for the options:** the options that are data (`rest`, `mcp`,
  `cors`, `limits`, `search`, `apiDocs`, `defaultLimit`) are `rumble::Options`
  in Rust; their TypeScript types, docs included, are generated from it
  with tsify into the wasm package's `.d.ts`. So are `onError`, `pubsub`,
  `otel`, `logger`, the webhook options (`JsOptions` in `rumble-wasm`) and
  the types of the catalog, addresses and MCP calls. TypeScript only holds
  the options that depend on your own types (`db`, `context`, `isAI`,
  `actions`, `onMcpCall`).
- **A crash of the engine** (TypeScript): a panic in the wasm engine is a bug of
  rumble, and nothing can be answered after it. It is logged, `onError` hears of
  it, and the process ends with code 1. What `onError` does asynchronously is lost.
  Run the server under something that starts it again, like a restart policy
  of Docker, systemd or Kubernetes. On Cloudflare Workers, where a process can't be
  ended, every further request fails.
- **Production defaults:** three things are open with
  `NODE_ENV === "development"` and closed otherwise, each with an option of its
  own. `apiDocs` shows how the API is built: GraphiQL, OpenAPI and its explorer,
  introspection and "did you mean" hints. `exposeErrors` shows clients the
  messages of unexpected errors, which otherwise only `onError` sees while
  clients get "Unexpected error.". `limits` bounds documents. So
  `apiDocs: true` is fine for a public API: the limits and the masked errors stay. With `otel`
  on, `onError(message, { traceId, path, error })` names the failed operation's trace,
  and the operation span keeps the real message, so log lines and traces
  find each other. In Rust, internal errors are `tracing` error events, and
  `on_error` runs inside the operation span (`tracing::Span::current()`).
  In TypeScript `otel` loads the package `@opentelemetry/api`; an app bundled
  without its packages passes it in: `otel: { api }`.
- **Secure by default:** lists of at most 100 rows, document limits like graphql-armor's (depth 6,
  complexity 5000, 50 directives, 15 aliases, 16 KiB per document; introspection has a
  bound of its own; a document that is too long or
  deep or has too many aliases is refused before your `context` runs), at most 100,000 rows in
  one answer (`limits.maxRows`: the `limit` of every list, or 100 where it has none, times those
  of the lists around it; three lists inside of each other need a `limit`, as they could return a
  million rows), at most 32 MiB in one answer or result of a subscription
  (`limits.maxResponseBytes`, error `RESPONSE_TOO_LARGE`), request bodies and
  WebSocket messages up to 1 MiB (413), queries cut after 30 s (`TIMEOUT`,
  504 over REST), POSTs only as JSON (a cross-site form can't run a
  mutation), GET and QUERY never run mutations, WebSockets only from this
  server's origin or the CORS origins and closed when `connection_init`
  doesn't come within 3 s, at most 100 operations at once on one of them, `nosniff` on every response and a strict
  Content-Security-Policy on the GraphiQL and Scalar pages, and a `: ping`
  every 5 s on event streams so proxies and servers keep quiet subscriptions open. The
  numbers are in `limits` and `defaultLimit`. How many connections a client may open is up to the
  proxy in front: rumble doesn't limit it. Responses over 1 KiB are gzipped for clients that accept
  it (`compression: false` when a proxy in front compresses).
  A list beyond `maxResponseBytes` stays in Postgres, which still builds it, so it costs
  time and memory there, up to `queryTimeoutMs`. Only where an app filter on a
  table in the middle takes a statement per level do its rows arrive first.
- **Edge:** on Cloudflare Workers the `workerd` import condition picks an
  engine loader without file access (`bun run test:workerd` checks it against
  Postgres). Vercel's Edge runtime is not supported; use its Node.js runtime.
- **Publishing:** `bun run build` bundles `lib/ts` with tsdown into `lib/dist`
  (ESM with `.d.ts`) next to the wasm builds in `lib/wasm`; `files` in `package.json`
  ships only those. `bun run test:pack` packs the tarball, installs it into a
  fresh plain-Node project with drizzle-orm and pg, serves a query and
  typechecks a consumer with `tsc --strict`. Needs Node 22 or later.

### Coming from rumble 0.x (Pothos and Yoga)

| Before (Pothos and Yoga)                         | Now                                                                                      |
| ------------------------------------------------ | ---------------------------------------------------------------------------------------- |
| `rumble({ db })`                                 | `await rumble({ db })` (the engine loads first)                                          |
| `abilityBuilder.users.allow(...)`                | `abilities.users.allow(...)`                                                             |
| `where` objects in abilities                     | the same Drizzle filter objects (or filter builders: `(p) => p.ownerId.eq(id)`)          |
| `.when((ctx) => ...)`                            | `.when(({ context }) => ...)`, also with `fields` and `isAI`                             |
| `allow("read")` next to `allow("read").when()`   | an error: keep the one you mean                                                          |
| rules that are `{}` or `{ where: {} }`           | an error: answer `"allow"` to grant every row                                            |
| several `filter("read")` on a table              | a row has to pass all of them; one was enough before                                     |
| a count of a table with `filter("read")`         | needs `isAllowed`, as it includes the rows the filter drops                              |
| `search: { enabled: true }`                      | `search: true`, or `search: { ... }` with settings                                       |
| `schemaBuilder.queryFields(...)` with Pothos     | `queryField(name, { type, args, resolve: ({ parent, args, context, guarded }) => ... })` |
| `createServer(createYoga())`                     | `serve({ fetch: r.handle })` with srvx, or any server that takes a fetch handler         |
| `createSofa()`                                   | `rest: true`                                                                             |
| `pubsub({ table }).updated(id)` after writes     | nothing; `updated(table, ids)` etc. only after raw SQL                                   |
| `ctx.abilities.posts.filter("read").query.many`  | `where: { RAW: await guarded.posts.sql("read") }`                                        |
| `.then(assertFindFirstExists)`                   | `guarded.posts.findFirstOrThrow(...)`                                                    |
| `.then(assertFirstEntryExists)` after a write    | `guarded.posts.updateOne(...)`, `deleteOne(...)`                                         |
| `mapNullFieldsToUndefined(args)`                 | gone: only leave out what a client left out                                              |
| `db.transaction(...)` beside rumble's writes     | `transaction(async ({ guarded, tx }) => ...)`, one transaction                           |
| `resolveRelationalRules`, statement size options | gone: a read is one SQL statement, whatever its depth                                    |
| `otel: { enabled: true }`                        | `otel: { tracer }` (or the global tracer)                                                |
| variables in spans and log lines                 | only with `includeVariables` or in development                                           |
| `cors: { origin }`                               | `cors: { origins: [...] }`, as in Rust                                                   |
| `implementObject({ adjust })`                    | `implementObject({ fields: (t) => ({ ... }) })`                                          |
| `implementQuery({ findMany, findFirst })`        | `queryField` with a resolver of your own, or a rule in `abilities`                       |
| `limit` in a rule, at most `defaultLimit`        | it takes the place of `defaultLimit`, also when it is larger                             |
| messages of thrown `RumbleError`s are masked     | clients read them; those of any other error stay masked                                  |
| an option rumble doesn't know                    | an error, as it may have restricted something                                            |
| SOFA webhooks                                    | `rest: { webhooks: true }`: `POST /webhook/{id}` and `terminationMessage` are gone       |
| REST: `GET` queries, `POST` mutations            | `QUERY` (or `GET`) queries; mutations use the verb in their name                         |
| `clientCreator({ outputPath, apiUrl })`          | same, on the engine's schema; runtime from `@m1212e/rumble/client`                       |
| `client.liveQuery.x(...)`                        | `client.subscribe.x(...)`: the query's subscription twin                                 |
| `nativeDateExchange` in your own urql client     | nothing: remove it and generate again, the client reads dates by the schema              |

Clients see some changes as well. Generate yours again, and look out for these in
queries written by hand:

| Before                                   | Now                                                                                  |
| ---------------------------------------- | ------------------------------------------------------------------------------------ |
| `where: { status: DRAFT }` on an enum    | `where: { status: { eq: DRAFT } }`                                                   |
| webhook bodies are the GraphQL result    | it is in `payload` of `{ kind, action: "next", id, payload }`; `complete` ends them  |
| webhooks to any URL, unsigned            | `https` and public addresses only; verify them with the `secret` from the start      |
| `Float` for a `numeric`                  | `Decimal`: text with every digit, `"19.90"`; `mode: "number"` keeps the `Float`      |
| `ID` for texts whose name ends with "id" | `ID` for primary keys, `String` for other texts                                      |
| one client per module, also on servers   | `createClient` for each request on servers, `client.reset()` after a login or logout |
| an answer of more than 32 MiB            | refused: ask for less, or raise `limits.maxResponseBytes` on the server              |
| three nested lists without a `limit`     | refused: give them a `limit`, or raise `limits.maxRows` on the server                |

### Using the generated client

An example usage might look like this:

```ts
import { client } from "./generated-client/client";

// once
const posts = await client.query.posts({ id: true, title: true });

// the current result, then again whenever it changes: every query of a table
// has a subscription twin of the same name
const users = await client.subscribe.users({ id: true, name: true });
console.log(users[0]?.name); // the awaited result is the data itself
const stop = users.subscribe((u) => console.log(u?.at(0)));
```

Queries and subscriptions work alike: awaiting one gives its first result, and
the result is also an observable (and a Svelte store) of the ones that follow.
`subscribe` answers the function that ends the subscription, which also carries it as `unsubscribe`, so both `stop()` and `stop.unsubscribe()` work. Awaiting a query gives the current data, also when the cache has an older one, which a subscriber gets first. Equal subscriptions share one. A result keeps its last data when an update fails; to hear about such failures, pass `onError` to `makeSubscription` (or `makeQuery`) when you build the client yourself. When the server ends a subscription for its age (`maxSubscriptionLifetimeSeconds`), the client starts it again. It does the same when the connection is lost or the server fails, for instance during a deploy: it waits up to a second, then longer after every failed attempt, up to 30 seconds, and goes on with the current result. `onError` hears of such an outage once. A subscription ends for good when the server refuses it (missing rights, an invalid request) or when the server fails on its first result, and a field of your own also when it is done or throws. With `autoIncludeIdField`, the generated client adds the id field to every selection of a type that has one, and the result types include it without it being selected.

If you build the urql client yourself, put `rumbleExchange` from
`@m1212e/rumble/client` below its cache and right above the exchanges that talk
to the API, as the generated `defaultOptions` do:

```ts
import { rumbleExchange } from "@m1212e/rumble/client";

const urqlClient = new Client({
  url: "/graphql",
  exchanges: [
    offlineExchange({ schema, storage }), // or cacheExchange
    rumbleExchange,
    subscriptionExchange({ forwardSubscription }), // only for WebSockets
    fetchExchange,
  ],
});
```

With it, the exchanges above see `client.subscribe.posts` as the query `posts`:
the cache keeps its result for `client.query.posts` and the other way round, an
offline cache shows it without a connection, and an exchange that answers
queries while a server renders the page answers it too. The API gets one
subscription. Only when that says nothing for two seconds, as a WebSocket without
a connection does, the client also asks once with a query, and awaiting the
subscription gives what the cache has until the current result is there. Without
the exchange, subscriptions work, but none of this.

#### Rendering on a server, and changing users

A client keeps what the API answered and joins equal requests, so it must belong
to one user. The exported `client` does on a page. Elsewhere (no `document`, as on
a server or in a worker) each of its requests stands alone. To render pages, make
a client for each of them, with the cookies of its visitor:

```ts
import { createClient } from "./generated-client/client";

const client = createClient({
  fetchOptions: { headers: { cookie: request.headers.get("cookie") ?? "" } },
});
```

After a login or logout without a page load, call `client.reset()`. It empties the
cache, open queries and subscriptions ask again with the new cookies, and answers
still on their way to the old user are dropped. Results your app stored itself are
up to you, and so is a WebSocket you opened, which has to connect again.

With `useExternalUrqlClient` the urql client is yours, cache included: make one per
request on a server and pass it to `createClient(urqlClient)`, and use a new one
after a login or logout.

`orderBy` sorts by its keys in their order. JSON objects may lose that on the
way, so what comes next can also go into `THEN`:
`orderBy: { title: asc, THEN: { id: asc } }`. The generated client does so by
itself. Rows that are equal in all of that come in the order of their primary
key (if the caller may read it), so no row is on two pages or on none. The same
goes for a page without `orderBy`, which is a list with a `limit` or an `offset`
in the request. A list without any of them isn't sorted, also when `defaultLimit`
or a rule cuts it.

The client hands out `Date` and `DateTime` values as `Date`s, going by the
schema, so text that looks like a date stays text. `BigInt` is a `number`, or a
`bigint` beyond `Number.MAX_SAFE_INTEGER`, and arguments take both. A `Decimal`
is a string, and arguments also take numbers.

> The client has special support for the svelte reactive state system (runes). If you read a subscription's result inside a svelte effect context, you get reactivity without subscribing to anything yourself. Please see [here](https://github.com/DeutscheModelUnitedNations/munify-chase/blob/f70c4484a92551b564c70603ebfd48d5b8cac637/src/lib/api/customClient.ts#L12) and [here](https://github.com/DeutscheModelUnitedNations/munify-chase/blob/f70c4484a92551b564c70603ebfd48d5b8cac637/src/routes/app/(launcher)/%2Bpage.svelte#L9C9-L9C23) for real world examples.
#### Client generation without a rumble instance

As an alternative to use the client generator with a fully instanciated rumble instance, you can also import the `generateFromSchema` function from rumble and pass it a standard `GraphQLSchema` object to generate the client:

```ts
import { generateFromSchema } from "@m1212e/rumble/client/generate";

await generateFromSchema({
  // a schema object: https://github.com/graphql/graphql-js/blob/60ae6c48b9c78332bf3d6036e7d931a3617d0674/src/type/schema.ts#L130
  schema: yourGraphQLSchemaObject,
  outputPath: "./generated",
});
```

The schema of a rumble API, in Rust or TypeScript, also tells the types of your
own scalars. If you get it by introspection, ask for them with
`getIntrospectionQuery({ specifiedByUrl: true })`.

This might become handy in separate code bases for api and client.

## Rust

The `rumble-rs` crate serves the same API from Rust, with Toasty models in
place of a Drizzle schema. [`example/rust`](example/rust) is a complete
project: `cargo run -p rumble-example`.

```rust
let r = rumble::rumble()
    .models(toasty::models!(User, Post))
    .driver(PostgreSQL::new(url)?)
    .context(|req: RequestHead| async move { Ok(Me { user_id: user_from(&req.headers)? }) })
    .connect()
    .await?;

r.abilities::<Post>().allow("read");
r.abilities::<Post>().allow(["update", "delete"]).when(|me: &Me| Post::fields().author_id().eq(me.user_id));

r.implement_object::<Post>();
r.implement_query::<Post>();

r.query_field("myPosts").resolve(|r: Resolve<Me>| async move {
    r.guarded.find_many(Post::filter_by_author_id(r.context.user_id)).await
});

let app = axum::Router::new().nest("/graphql", rumble::axum::router(r));
```

GraphQL is on from the start; REST, MCP and fuzzy search once you add
`.rest(true)`, `.mcp(true)` or `.search(true)`. Pass a `RestConfig`, `McpConfig`
or `Search` instead of `true` to change their settings.

Configure everything before the first request: the schema is built then, and
later configuration panics. Call `r.build()?` to fail early instead.

The API's names are camelCase: `author_id` is `authorId`, and the model
`ReadingList` has the queries `readingLists` and `readingList`.

Field signatures come from the Rust types. Derive `rumble::Args` for
arguments (doc comments become their descriptions), `rumble::Output`,
`rumble::Input`, `rumble::Enum` and `rumble::Scalar` for your own types.
Return a model (`Post`, `Option<Post>`, `Vec<Post>`) and rumble reads it again
through the caller's abilities.

```rust
#[derive(rumble::Args)]
struct GreetingArgs {
    /// How often to greet.
    times: Option<i32>,
}

r.implement_object::<User>().field("greeting").resolve(|r: Resolve<Me, GreetingArgs, User>| async move {
    Ok(format!("Hello {}", r.parent.name).repeat(r.args.times.unwrap_or(1) as usize))
});
```

[Serde](https://serde.rs) reads and writes the values of your own scalars, so
its attributes can convert or refuse them in both directions. Clients get the
error's text.

```rust
/// A lowercase name for URLs.
#[derive(Clone, Debug, toasty::Embed, serde::Serialize, serde::Deserialize, rumble::Scalar)]
#[serde(try_from = "String", into = "String")]
struct Slug(String);

impl TryFrom<String> for Slug {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let slug = text.trim().to_lowercase().replace(' ', "-");
        if slug.is_empty() { Err("a slug can't be empty") } else { Ok(Self(slug)) }
    }
}
```

`into` also needs an `impl From<Slug> for String`. A newtype without
these attributes is sent as the value it wraps. REST and MCP describe a scalar
by the type Serde reads, here a string.

With `toasty::Embed`, a scalar can also be the type of a model's field. The
column is that scalar in the API then, and filters check and convert their
values. `rumble::EmailAddress`, `PhoneNumber` and `PersonName` are built in;
make one with `"ada@example.org".parse()?`.

```rust
#[derive(Debug, toasty::Model)]
struct User {
    #[key]
    id: String,
    email: EmailAddress,
    slug: Option<Slug>,
}
```

Toasty reads rows without the checks, so an old invalid value doesn't fail the
list it is in. Keys stay an `ID`.

Limit a rule to some columns with `columns`, and use `keep` for checks the
database can't do. A rule that returns `None` grants nothing.

```rust
r.abilities::<User>().allow("read").columns(|u| (u.id(), u.name()));
r.abilities::<Post>().allow("update").when(|me: &Me| me.user_id.map(|id| Post::fields().author_id().eq(id)));
r.abilities::<Post>().filter("read").keep(|me: &Me, post| me.may_see(&post.title));
```

Embedded types (`#[derive(toasty::Embed)]`) come along with their model:

- A struct is an object, and clients filter and sort by its fields:
  `where: { address: { city: { eq: "Bonn" } } }`.
- A newtype (`struct Email(String)`) is the value it wraps, also as a key.
  With `rumble::Scalar` it is that scalar.
- An enum without data is a GraphQL enum.
- An enum with data is an object with `variant` and a field per variant that
  has data: `contact { variant mail { address } }`. Clients filter it by
  `variant` only, and can't sort by it.
- A `#[document]` field reads like a struct. A list of structs has no filter.

Name such a field for `columns` with `rumble::column`:
`.columns(|u| (u.id(), rumble::column(u.address())))`. An update through
`r.guarded` replaces an embedded struct as a whole.

Clients read and write a `uuid` as its text and bytes (`Vec<u8>`) as base64. With
Toasty's features, `jiff` times are ISO 8601 text, `rust_decimal` numbers a
`Decimal`, and network addresses text.

Rules compare the fields of an embedded type, or ask for a variant:

```rust
r.abilities::<User>().allow("read").when(|_: &Me| User::fields().address().city().eq("Bonn"));
r.abilities::<User>().allow("update").when(|_: &Me| {
    let mail = User::fields().contact().mail();
    mail.address().eq("ada@example.org").and(mail.verified().eq(true))
});
```

Comparing a whole struct works too. A rule that compares a whole enum with data
(`contact().eq(Contact::None)`) is an error, as Toasty 0.12 answers it wrong:
ask for `contact().is_none()`.

`r.guarded` reads and writes through the caller's abilities.
`find_first_or_throw`, `update_or_throw` and `delete_or_throw` fail with
`NOT_FOUND` instead of answering nothing. `update_one` and `delete_one` return
the row itself, and change nothing unless exactly one row matches. TypeScript
has the same methods (`updateOrThrow`, `updateOne`).

A write that fails changes nothing, also when a row it would return hides a
column that isn't an `Option`. The caller needs no right to columns the model
fills in (`#[default]`, `#[update]`), except for a `#[default]` that is another
value every time, like the current time: grant that column to those who create.
`r.guarded` refuses `include` and queries or inserts through a relation
(`user.posts()`): use the foreign key.

Deleting is up to your foreign keys, as in TypeScript: `r.guarded` deletes the
matching rows of that model, and `ON DELETE` in the database decides about the
rows that refer to them. **Toasty doesn't create foreign keys yet, so write them
into a migration yourself.** Without one, a deleted user's posts stay and refer
to a user that is gone.

```sql
ALTER TABLE "posts"
    ADD FOREIGN KEY ("author_id") REFERENCES "users" ("id") ON DELETE CASCADE;
```

Toasty's own `delete` (`tx.toasty`) ignores `ON DELETE`: it deletes the rows of
a required relation and clears the key of an optional one.

`r.transaction(|tx| ...)` shares one transaction between `tx.guarded` and your own
Toasty queries on `tx.toasty` (an `Err` rolls back). Fields hidden by a
column grant read as `None` when they are an `Option`; otherwise reading the
row fails. Offer a mutation to AI agents with `.mcp()`.

The features `axum` and `tower` serve rumble over HTTP, and `postgres` and
`redis` add `pubsub::PostgresPubSub` and `pubsub::RedisPubSub`, which share
the TS package's message format. Messages name models, so Rust and TS servers can
share a broker only if both call a model the same (`post` here and `posts` there
don't match).

## Developing

The guidelines for the code are in [CONTRIBUTING.md](CONTRIBUTING.md).

```sh
bun install
bun run build:wasm                     # the engine as wasm into lib/wasm, with wasm-pack (needs rustup)
bun test                               # needs Postgres (DATABASE_URL or localhost, `bun run dev:docker`)
bun run test:rust                      # all Rust tests, needs Postgres (DATABASE_URL or localhost)
bun run typecheck && bun run test:workerd
bun run test:pack                      # packed tarball in plain Node
bun run bench                          # request benchmarks against Postgres
cargo fmt --all                        # Rust style (rustfmt.toml); the pre-commit hook runs it
bun run lint:rust                      # rustfmt and Clippy, as CI and the pre-push hook run them
```

Everything is built from dependencies, without scripts that download things:
`wasm-pack` is an npm dev dependency (its `wasm-opt` flags are in
`lib/crates/rumble-wasm/Cargo.toml`, and it uses the wasm-bindgen version of
`Cargo.lock`), and GraphiQL, React and Scalar are pinned npm dev dependencies:
the crate's `build.rs` compiles them in (so run `bun install` before
`cargo build`), and `bun run build:wasm` gzips them into `lib/wasm/assets` for
the npm package. Both take the files listed in
`lib/crates/rumble/ui-assets.json`; to update a UI, bump its version in
`package.json` and build again.

To publish the Rust crates, set `publish = true` and the version in
`Cargo.toml`, and run `bun run ui-assets:rust`, which puts the gzipped UI files
into the `rumble-rs` package so it builds without npm.

Where things live (every Rust module starts with a comment saying what it does):

| Part                  | Engine (`lib/crates/rumble-core/src`)                                                      | Rust API (`lib/crates/rumble/src`)       | TypeScript (`lib/ts`)                   |
| --------------------- | ------------------------------------------------------------------------------------------ | ---------------------------------------- | --------------------------------------- |
| Setup and options     | `builder.rs`, `engine.rs`                                                                  | `setup.rs`, `instance.rs`                | `index.ts` (the API), `options.ts`      |
| Models                | `meta.rs`, `meta/`                                                                         | Toasty models                            | `catalog.ts` (from Drizzle)             |
| Abilities and filters | `abilities/`, `filter/`, `where_input.rs`                                                  | `abilities.rs`                           | `types/abilities.ts`, `types/schema.ts` |
| GraphQL schema        | `graphql/`, `types.rs`, `scalars/`                                                         | `models.rs`, `fields.rs`, `signature.rs` | `types/graphql.ts`, `types/fields.ts`   |
| Reading and writing   | `plan/` (one statement per read), `loader/`, `batch.rs`, `heavy.rs`, `tx/`                 | `guarded.rs`, `resolve.rs`               | `tools.ts`, `transaction.ts`            |
| Transports            | `http/`, `rest/`, `mcp/`, `document/`, `ws.rs`, `webhook/`, `ui.rs`                        | `axum.rs`, `tower.rs`                    | `transport.ts`                          |
| Query subscriptions   | `graphql/subscription.rs`, `subscriptions.rs`, `multiplex.rs`, `pubsub/`, `change_feed.rs` | `pubsub/` (Postgres, Redis)              | `pubsub.ts`                             |

Everything only JavaScript needs is in `lib/crates/rumble-wasm`, whose modules
mirror the TypeScript side. `catalog.rs` there turns the Drizzle schema into
Toasty models. The other crates know nothing about wasm; only the tests of
`rumble-core` use the catalog, to describe their models as JSON.

## Waiting on Toasty

The engine works around these until they are fixed upstream:

- A null in a list becomes a row of the items instead of an array: a marker stands
  for it until the statement runs (`sql_bridge/null_items.rs`).
- Quotes in the names of tables and columns are not escaped: the catalog doubles
  them.
- Text array parameters are typed by their element.
- Deleting a row deletes its has-many rows too, and never ends when a table has
  a relation to itself: `loader/write.rs` writes the `DELETE` itself.
- Migrations create no foreign keys
  ([toasty#366](https://github.com/tokio-rs/toasty/issues/366)): Rust apps write
  them by hand.
- Null checks in optional embedded values and paths to the variant of an enum
  with data, where you put a rule into a Toasty query of your own:
  `filter/fitting.rs` compares the columns behind embedded values instead.
- Comparing an enum with data as a whole panics or matches the wrong rows:
  `abilities/resolve.rs` refuses such rules.
- Toasty spawns a task per connection, so the wasm build pumps a tokio runtime
  from the JS event loop (`lib/crates/rumble-wasm/src/runtime.rs`).
