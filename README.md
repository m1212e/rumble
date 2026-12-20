# rumble

rumble turns your [Drizzle](https://orm.drizzle.team) schema into a GraphQL, REST and
MCP API with abilities (inspired by [CASL](https://casl.js.org)): you say who may read
and write which rows and columns, rumble applies it to every query, nested relations,
live queries and writes included. It comes with a typed client generator with live
queries.

One engine, written in Rust on [Toasty](https://github.com/tokio-rs/toasty),
serves rumble for TypeScript (compiled to wasm) and for Rust. It builds the
GraphQL schema, resolves abilities, runs every query and speaks HTTP, SSE,
WebSockets and REST. Hosts supply the database driver, the request context
and their own resolvers. Postgres only.

```sh
bun add @m1212e/rumble drizzle-orm graphql
npm i @m1212e/rumble drizzle-orm graphql
```

A commented example app is in [example/src/main.ts](./example/src/main.ts)
(`bun run dev:docker`, `bun run dev:example:seed`, `bun run dev:example`).

Reads go out as **one SQL statement** per root field: the engine compiles
the whole GraphQL selection, nested relations included, into a single
Postgres query (correlated subqueries with `jsonb_agg`, like Drizzle's
relational queries). Ability filters, column masks (`CASE WHEN`), limits
and ordering all run inside that statement, and one JSON string crosses the
wasm boundary. Toasty keeps the schema, the writes and your own queries.
Should the planner meet an expression it can't compile, that read falls back
to one query per relation level and records a `rumble.plan.fallback` span.

| Path                     | What it is                                                                                       |
| ------------------------ | ------------------------------------------------------------------------------------------------ |
| `lib/crates/rumble`      | The engine (crate `rumble-rs`, imported as `rumble`), with the typed Rust API and an axum router |
| `lib/crates/rumble-wasm` | wasm bindings, a Toasty driver backed by a JS database client                                    |
| `lib/ts`                 | The TypeScript package (`@m1212e/rumble`) on top of the wasm build                               |

## TypeScript

```ts
import { drizzle } from "drizzle-orm/node-postgres";
import { rumble } from "@m1212e/rumble";

const db = drizzle({ client: pool, relations });
const r = await rumble({
  db,
  context: async (request) => ({ userId: await userFrom(request) }),
  search: true, // pg_trgm fuzzy search on list queries
  rest: true, // QUERY or GET /api/users, GET /api/user/{id}, /api/openapi.json
});

r.abilityBuilder.users.allow("read");
r.abilityBuilder.posts.allow("read").when(({ userId }) => ({
  where: (p) => p.published.eq(true).or(p.ownerId.eq(userId)),
  columns: ["id", "title", "ownerId"],
}));
r.abilityBuilder.posts.filter("read").by(({ entities }) => entities); // app level checks

const User = r.implementObject({
  table: "users",
  fields: {
    fullName: {
      type: "String",
      resolve: (u) => `${u.firstName} ${u.lastName}`,
    },
  },
});
r.implementObject({ table: "posts" });
r.implementQuery({ table: "users" }); // users, user(id), and live: subscription { users }
r.implementCount({ table: "posts" });
r.mutationField("rename", {
  type: User,
  args: { id: "String!", name: "String!" },
  // reads and writes through the caller's abilities
  resolve: async (_root, args, _ctx, { db }) =>
    (
      await db.users.update({
        where: (u) => u.id.eq(args.id),
        set: { firstName: args.name },
      })
    )[0],
});

Bun.serve({ fetch: r.handle }); // GraphQL (GET/POST), SSE subscriptions, GraphiQL, REST
```

- **Drizzle in resolvers.** `await abilities.posts.sql("read")` is the
  caller's ability as a Drizzle condition: `where: { RAW: canRead }` in
  relational queries, `.where(canRead())` in selects (rows only; column
  masks and application filters stay with the engine).
  `transaction(async ({ db, drizzle }) => ...)` runs the engine's reads and
  writes and your Drizzle queries in one transaction (node-postgres); a throw
  rolls back, and live queries hear of the writes after commit:

  ```ts
  r.mutationField("publish", {
    type: Post,
    args: { id: "ID!" },
    resolve: (_, { id }, ctx, { transaction }) =>
      transaction(async ({ db, drizzle }) => {
        const [post] = await db.posts.update({ where: (p) => p.id.eq(id), set: { published: true } });
        await drizzle.insert(auditLog).values({ postId: id, by: ctx.userId });
        return post;
      }),
  });
  ```
- **Client generation.** `await r.clientCreator({ outputPath: "./src/generated", apiUrl })`
  writes a typed urql client (`client.query`,
  `liveQuery`, `mutate`, `subscribe`, graphcache), importing its runtime from
  `@m1212e/rumble/client`. Run it in development, e.g. on server start.
- **Live queries.** Every query has a subscription twin that sends the
  result again when it may have changed. Writes carry the keys of their
  rows: a live query runs again when it holds one of them, when a new or
  updated row passes its list filter (asked of Postgres with the row's key),
  or when the row can join a relation it reads. rumble's own writes announce
  themselves; after raw SQL call `r.updated("posts", [id])`,
  `r.inserted(...)`, `r.deleted(...)`, or `r.changed("posts")` when you
  don't know the rows. Each instance decides for its own live queries, so
  with several instances pass `pubsub: postgresPubSub(pool)` or
  `redisPubSub({ publisher, subscriber })`.
- **Subscription fields:** `r.subscriptionField("ticker", { type, args, subscribe: async function* (args, ctx, tools) {...} })`
  streams your own events; object types are read through the caller's
  abilities at every event.
- **Nothing outlives its client:** stopped subscriptions free everything
  (a subscription field's `signal` aborts and its generator returns), an
  iterator from `r.subscribe` that nobody reads any more is collected and
  stopped, and `maxSubscriptionLifetimeSeconds` ends every subscription
  after that long with the error code `SUBSCRIPTION_EXPIRED`, so clients
  resubscribe. `r.activeSubscriptions()` counts what runs.
- **Scaling live queries:** equal live queries (same query and variables,
  callers whose abilities resolve the same, no custom code reading the
  context) share one run per change (`multiplexLiveQueries`, default on;
  `r.sharedSubscriptionGroups()` counts the groups). Changes arriving
  within `liveQueryDebounceMs` (default 100) cause one run, with one
  Postgres probe for all rows that may enter a list. Changes made while a
  pubsub publish is under way go out together, merged per table. NOTIFY
  is fine for a few instances; prefer Redis for many instances or heavy
  write traffic.
- **Writes from elsewhere** (experimental): `changeFeed: true` (or
  `{ slot, intervalMs, schema }`) follows writes made outside rumble
  through Postgres logical decoding (needs `wal_level = logical`; drop the
  slot when you turn it off).
- **Context that follows the caller:** over WebSocket and SSE, live queries
  and subscription fields build the context again (and re-resolve
  abilities) before each run, so revoked rights apply at the next change
  and a context that throws ends the subscription.
- **WebSockets** (`graphql-transport-ws`): `r.handleWebSocket(socket, request)`
  for standard sockets (Deno, Cloudflare, `ws`), or `r.websocket({ send, close }, request)`
  for handler style servers like Bun. The context gets the client's
  `connectionParams`.
- **REST** (`rest: true` or `rest: { basePath, relationDepth, webhooks }`):
  one route per root field, in SOFA's shape. Queries answer `QUERY` with
  the arguments as a JSON body (and `GET` with a query string). Mutations
  answer `POST`, or the verb their name starts with: `deleteBook(id: ID!)`
  is `DELETE /api/deleteBook/{id}`, likewise `put`, `patch`, `post`.
  Related rows come as their key (`"author": { "id": "a1" }`) after
  `relationDepth` levels in full (default 0). `webhooks` delivers
  subscriptions to URLs like SOFA did (`POST /api/webhook`,
  `POST`/`DELETE /api/webhook/{id}`, `maxSubscriptionWebhookLifetimeSeconds`,
  `terminationMessage`; stopping twice is fine, and the routes exist only
  with subscriptions). OpenAPI 3.2 at `/api/openapi.json`, grouped by
  entity (one tag per object type, described by its docs; counts and other
  scalar fields join the query their name starts with). With `apiDocs`
  (development by default, like GraphiQL) `GET /api` in a browser serves a
  [Scalar](https://scalar.com) explorer.
- **Docs UIs without CDNs:** GraphiQL and the API reference come with
  rumble (their npm packages, pinned in `package.json`) and load their files
  from `<page>/_assets/`, with Scalar's telemetry, proxy and web fonts off.
  Rust compiles them in (feature `ui`, on by default, about 2 MB); the TS
  package reads them from its files on Node, Bun and Deno, so the wasm
  stays small. Edge runtimes serve the OpenAPI JSON but not the pages.
- **Status codes:** errors carry a code that REST and MCP answer with:
  `NOT_FOUND` 404 (a single row that isn't there or isn't visible),
  `FORBIDDEN` 403 (denied writes), `UNAUTHENTICATED` 401, `BAD_REQUEST`
  400. Throw `new RumbleError("Admins only.", { code: "FORBIDDEN" })` from
  resolvers (Rust: `Error::forbidden(...)`, `Error::not_found`,
  `Error::unauthenticated`). A `context` that throws a `RumbleError`
  answers 401 unless it has another code; any other error is 500.
- **MCP for AI agents** (`mcp: true` or `mcp: { path, mutations, relationDepth, instructions }`):
  `/mcp` speaks the Model Context Protocol over Streamable HTTP (2026-07-28 and
  the `initialize` based versions). Every query is a tool; mutations one by
  one with `mcp: true` on the field (`mcp: { confirm: true }`: the first call
  answers with a preview, the agent calls again with `confirm: true`), or all
  with `mutations: true`. Calls run through the caller's abilities, with the
  context built as for any request (`extra.mcp` is `true`). Single-row
  queries are resources (`rumble://post/{id}`, `resources/read`), and
  `subscriptions/listen` (2026-07-28) with `resourceSubscriptions` streams
  `notifications/resources/updated` as server-sent events whenever a
  subscribed row changes, through live queries and the caller's abilities.
  `oauth: { resource, authorizationServers }` makes the endpoint an OAuth
  protected resource (RFC 9728 metadata at
  `/.well-known/oauth-protected-resource/mcp`, 401 with `WWW-Authenticate`
  without a token or when `context` throws an unauthenticated error); the
  context function checks the token. `onMcpCall(call, ctx)` sees every tool
  call (`tool`, `arguments`, `outcome`: done, preview or failed) for an
  audit log.
- **Privacy from AI:** `r.abilityBuilder.users.hideFromAI(["email", "iban"])`
  hides columns from AI callers on every row, whatever their rules grant;
  `hideFromAI()` without columns hides the table. Callers over MCP are AI
  callers, and `isAI: (ctx) => ctx.agent` marks others (an agent's token on
  GraphQL). MCP offers no tools or fields for what is hidden, and AI callers
  can't filter or sort by a hidden column.
- **Own types:** `r.enumType("Mood", { values: ["HAPPY", "SAD"] })`,
  `r.scalar("Cents", { parse, serialize })`, `r.inputType("PointInput", { fields, validate })`
  and `r.objectType("Point", { fields })` return their name as a typed
  string: use it (or `r.nonNull(Mood)`, `r.list(...)`) in `args` and `type`,
  and the resolver's arguments are typed from it.
- **Built-in scalars:** `EmailAddress`, `PhoneNumber` (E.164, real
  per-country rules), `PersonName`, `Address` and the validated
  `AddressInput`, in the engine for both languages. `normalizeEmailAddress`,
  `normalizePhoneNumber`, `normalizePersonName` and `parseAddressInput`
  run the same checks on values from elsewhere (OIDC claims).
- **Tracing and logs:** the engine reports its work as `tracing` spans with
  OpenTelemetry's names: operations (`graphql.execute`, `graphql.subscribe`,
  one `graphql.subscribe.event` per result), ability checks, app filters,
  every SQL statement (`db.query`, named `SELECT`/`INSERT`/..., with
  `db.query.text`), MCP requests (`tools/call user`), pubsub
  publish/receive, webhook deliveries and change feed reads. In TS,
  `otel: { tracer }` maps them to OpenTelemetry and `logger: { logger: pino() }`
  logs operations. In Rust they go to your `tracing` subscriber (with
  `tracing-opentelemetry` to OpenTelemetry), and operation spans become
  children of your HTTP request span.
- **One source for the options:** the options that are data (`rest`, `mcp`,
  `cors`, `limits`, `search`, `apiDocs`, `defaultLimit`) are `rumble::Options`
  in Rust; their TypeScript types, docs included, are generated from it
  with tsify into the wasm package's `.d.ts`. Only function options
  (`context`, `isAI`, `onError`, `pubsub`, `otel`, webhook `send`) are
  written in TypeScript.
- **Production defaults:** introspection, GraphiQL and unlimited queries are
  only on with `apiDocs` (default: `NODE_ENV === "development"`); unexpected
  errors reach clients as "Unexpected error." and `onError`. With `otel`
  on, `onError(message, { traceId })` names the failed operation's trace,
  and the operation span keeps the real message, so log lines and traces
  find each other. In Rust, internal errors are `tracing` error events, and
  `on_error` runs inside the operation span (`tracing::Span::current()`).
- **Secure by default:** document limits as graphql-armor's (depth 6,
  complexity 5000, 50 directives, 15 aliases, 1000 tokens, no introspection
  and no "did you mean" hints; `apiDocs` lifts them), request bodies and
  WebSocket messages up to 1 MiB (413), queries cut after 30 s (`TIMEOUT`,
  504 over REST), POSTs only as JSON (a cross-site form can't run a
  mutation), GET and QUERY never run mutations, WebSockets only from this
  server's origin or the CORS origins and closed when `connection_init`
  doesn't come within 3 s, `nosniff` on every response and a strict
  Content-Security-Policy on the GraphiQL and Scalar pages, and a `: ping`
  every 15 s on event streams so proxies keep quiet subscriptions open. All
  are in `limits`. Responses over 1 KiB are gzipped for clients that accept
  it (`compression: false` when a proxy in front compresses).
- **Edge:** the package resolves a workerd or Vercel Edge build of the engine
  through the `workerd` and `edge-light` export conditions
  (`bun run test:workerd` checks Cloudflare's runtime against Postgres).
- **Publishing:** `bun run build` bundles `lib/ts` with tsdown into `lib/dist`
  (ESM with `.d.ts`) next to the wasm builds in `lib/wasm`; `files` in `package.json`
  ships only those. `bun run test:pack` packs the tarball, installs it into a
  fresh plain-Node project with drizzle-orm and pg, serves a query and
  typechecks a consumer with `tsc --strict`. Needs Node 22 or later.

### Coming from rumble 0.x (Pothos and Yoga)

| Before (Pothos and Yoga)                         | Now                                                                |
| ------------------------------------------------ | ------------------------------------------------------------------ |
| `rumble({ db })`                                 | `await rumble({ db })` (the engine loads first)                    |
| `where` objects in abilities                     | filter builders: `(p) => p.ownerId.eq(id)`                         |
| `schemaBuilder.queryFields(...)` with Pothos     | `queryField(name, { type, args, resolve })`                        |
| `createYoga()`                                   | `handle(request)`, a fetch handler                                 |
| `createSofa()`                                   | `rest: true`                                                       |
| `pubsub({ table }).updated(id)` after writes     | nothing; `updated(table, ids)` etc. only after raw SQL             |
| `ctx.abilities.posts.filter("read").query.many`  | `where: { RAW: await abilities.posts.sql("read") }`                |
| `db.transaction(...)` beside rumble's writes     | `transaction(async ({ db, drizzle }) => ...)`, one transaction     |
| `resolveRelationalRules`, statement size options | gone: a read is one SQL statement, whatever its depth              |
| `otel: { enabled: true }`                        | `otel: { tracer }` (or the global tracer)                          |
| `cors: { origin }`                               | `cors: { origins: [...] }`, as in Rust                             |
| SOFA webhooks                                    | `rest: { webhooks: true }`, same routes and options                |
| REST: `GET` queries, `POST` mutations            | `QUERY` (or `GET`) queries; mutations use the verb in their name   |
| `clientCreator({ outputPath, apiUrl })`          | same, on the engine's schema; runtime from `@m1212e/rumble/client` |

### Using the generated client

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

> The client has special support for the svelte reactive state system (runes). If you run a live query which deploys a subscription inside a svelte effect context, you will get reactivity without subscribing to anything right out of the box. Please see [here](https://github.com/DeutscheModelUnitedNations/munify-chase/blob/f70c4484a92551b564c70603ebfd48d5b8cac637/src/lib/api/customClient.ts#L12) and [here](https://github.com/DeutscheModelUnitedNations/munify-chase/blob/f70c4484a92551b564c70603ebfd48d5b8cac637/src/routes/app/(launcher)/%2Bpage.svelte#L9C9-L9C23) for real world examples.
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
This might become handy in separate code bases for api and client.

## Rust

```rust
#[derive(toasty::Model)]
struct Post {
    #[key]
    id: String,
    title: String,
    published: bool,
    #[index]
    owner_id: String,
    #[belongs_to(key = owner_id, references = id)]
    owner: toasty::Deferred<User>,
}

struct Me { id: String }

// the same options as TS' `await rumble({...})`, checked at compile time
let mut b = rumble::rumble()
    .models(toasty::models!(User, Post))
    .driver(PostgreSQL::new(url)?)
    .default_limit(100)
    .search(Search::threshold(0.3))
    .api_docs(cfg!(debug_assertions)) // introspection, GraphiQL, unmasked errors, no limits
    .cors(Cors::origins(["https://app.example.com"]).credentials())
    .rest(RestConfig::default().relation_depth(1))
    .pubsub(PostgresPubSub::connect(url).await?) // feature "postgres"; RedisPubSub with "redis"
    .build()
    .await?;
b.allow::<User>("read");
b.allow::<Post>("read").when(Post::fields().published().eq(true));
b.allow::<Post>("read").when(|me: &Me| Post::fields().owner_id().eq(&me.id));
b.implement_object::<User>();
b.implement_object::<Post>();
b.implement_query::<Post>();
// the GraphQL signature comes from the Rust types:
// hello(name: String!, loud: Boolean): Greeting!
#[derive(rumble::Args)]
struct Hello { name: String, loud: Option<bool> }

/// A greeting.
#[derive(rumble::Output)]
struct Greeting { text: String, word_count: i32 }

b.query_field("hello").resolve(|r: rumble::Resolve<Me, Hello>| async move {
    let text = format!("hello {}", r.args.name);
    Ok(Greeting { word_count: 2, text: if r.args.loud == Some(true) { text.to_uppercase() } else { text } })
});
let rumble = b.finish()?;

// feature "axum": GraphQL, SSE, WebSockets, GraphiQL and REST in one router
let app = axum::Router::new().nest(
    "/graphql",
    rumble::axum::router(rumble, |req: RequestHead| async move {
        Ok(Me { id: user_from(&req.headers)? })
    }),
);

// feature "tower": the same without WebSockets, as a tower::Service over
// plain http types, for hyper or any tower stack
let service = rumble::tower::service(rumble, |req: RequestHead| async move {
    Ok(Me { id: user_from(&req.headers)? })
});
```

In a resolver, `r.ability::<Post>("read").await?` is the caller's ability
for your own Toasty queries (`Post::filter(...)`), and `r.begin().await?`
opens a transaction: `tx.db()` for Toasty, `tx.session()` for the engine,
`tx.commit().await?` (dropping it rolls back).

Custom fields are typed like Juniper's: `#[derive(rumble::Args)]` for
arguments, `#[derive(rumble::Output)]` and `#[derive(rumble::Input)]` for
object and input types, `#[derive(rumble::Enum)]` for enums (values in
SCREAMING_SNAKE_CASE, `#[rumble(name = "...")]` renames); `String`, `bool`, `i32`, `i64` (`BigInt`), `f64`,
`rumble::Id`, `Option<T>` and `Vec<T>` are built in. `b.subscription_field("ticks").stream(|r: Resolve<Me, Args>| stream)`
adds a subscription field, and `rumble.updated("posts", ["p1"])` (also
`inserted`, `deleted`, `changed`) announces raw writes, and field names become
camelCase. `rumble::Raw` with `.arg(...)`/`.returns(...)` writes a
signature by hand. The built-in scalars are in `rumble::scalars`
(`normalize_email_address`, `parse_address_input`, ...). Actions can be strings or your own enum
(`impl rumble::Action`). `.telemetry(TelemetryConfig::default().redact(..))`
sets what operation spans carry (document, variables). Setup option `.mcp(McpConfig::default())` serves MCP; `b.hide_columns_from_ai::<User>(["email"])`,
`b.hide_from_ai::<Payment>()` and `b.is_ai(|me: &Me| me.agent)` keep data from
AI callers. Features `postgres` and `redis` add
`pubsub::PostgresPubSub` and `pubsub::RedisPubSub`, which share the TS
package's channel and message format, so Rust and TS servers can mix.

## Developing

```sh
bun install
bun run build:wasm                     # the engine as wasm into lib/wasm, with wasm-pack (needs rustup)
bun test                               # needs Postgres (DATABASE_URL or localhost, `bun run dev:docker`)
bun run test:rust                      # cargo test -p rumble-rs --all-features, needs DATABASE_URL
bun run typecheck && bun run test:workerd
bun run test:pack                      # packed tarball in plain Node
bun run bench                          # request benchmarks against Postgres
cargo fmt --all                        # Rust style (rustfmt.toml); the pre-commit hook runs it
```

Everything is built from dependencies, without scripts that download things:
`wasm-pack` is an npm dev dependency (its `wasm-opt` flags are in
`lib/crates/rumble-wasm/Cargo.toml`, and it uses the wasm-bindgen version of
`Cargo.lock`), and GraphiQL, React and Scalar are pinned npm dev dependencies:
the crate's `build.rs` compiles them in (so run `bun install` before
`cargo build`), and `tsdown` copies them into `lib/dist/assets` for the npm
package (from source, the TS side reads them from `node_modules`).
Both take the files listed in `lib/crates/rumble/ui-assets.json`; to update a
UI, bump its version in `package.json`.

Where things live (every Rust module starts with a comment saying what it does):

| Part                  | Rust (`lib/crates/rumble/src`)                                       | TypeScript (`lib/ts`)                    |
| --------------------- | -------------------------------------------------------------------- | ---------------------------------------- |
| Setup and options     | `setup.rs`, `options.rs`, `lib.rs`                                   | `index.ts` (the API), `options.ts`       |
| Models                | `catalog.rs`, `meta.rs`                                              | `catalog.ts` (from Drizzle)              |
| Abilities and filters | `abilities.rs`, `filter.rs`, `where_input.rs`                        | `abilities.ts`, `filters.ts`             |
| GraphQL schema        | `graphql/` (config, queries, live queries), `types.rs`, `fields.rs`  | `customTypes.ts`, `types.ts`             |
| Reading and writing   | `plan.rs` (one statement per read), `loader.rs`, `batch.rs`, `tx.rs` | `tools.ts` (resolver tools), `driver.ts` |
| Transports            | `http.rs`, `rest.rs`, `ws.rs`, `mcp.rs`, `webhook.rs`, `ui.rs`       | `transport.ts`                           |
| Live queries          | `pubsub.rs`, `multiplex.rs`, `change_feed.rs`                        | `pubsub.ts`                              |

The wasm bindings (`lib/crates/rumble-wasm/src`) mirror the TS side: `builder.rs`,
`engine.rs`, `filters.rs`.

## Waiting on Toasty

The engine works around these until they are fixed upstream:

- `LIKE` or other binary operators in `ORDER BY` panic ("cannot resolve column
  in free context"), and pg_trgm has no operators: search goes through
  `sql_bridge`, which rewrites marked expressions into raw SQL.
- A list value inside `IN` is read as a record: array columns compare with
  `@>`/`<@` instead.
- Text array parameters are typed by their element.
- Toasty spawns a task per connection, so the wasm build pumps a tokio runtime
  from the JS event loop (`lib/crates/rumble-wasm/src/runtime.rs`).
