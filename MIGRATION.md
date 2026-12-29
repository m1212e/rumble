# Coming from rumble 0.x

rumble 1.0 does not use pothos and yoga anymore. The concepts stayed the same, but some names and a few defaults changed.

Two things to do first:

- `rumble()` is async now, so call it with `await`.
- It no longer returns single functions but one object. This guide calls it `r`.

## Abilities

| Before                                          | Now                                                                                          |
| ----------------------------------------------- | -------------------------------------------------------------------------------------------- |
| `abilityBuilder.users.allow(...)`               | `r.abilities.users.allow(...)`                                                               |
| `.when((ctx) => ...)`                           | `.when(({ context }) => ...)`                                                                |
| `allow("read")` next to `allow("read").when()`  | an error, keep the one you mean                                                              |
| conditions like `{}` or `{ where: {} }`         | an error, return `"allow"` to allow everything                                               |
| several `filter("read")` on a table             | a row has to pass all of them, before one was enough                                         |
| counting a table which has a `filter("read")`   | pass `isAllowed` to `implementCount`, the count ignores the filter                           |
| `limit` of an ability, at most `defaultLimit`   | replaces `defaultLimit`, even if it is larger                                                |
| `ctx.abilities.posts.filter("read").query.many` | `guarded.posts.findMany()`, or `await guarded.posts.sql("read")` in your own drizzle queries |

## Queries and mutations

| Before                                     | Now                                                                |
| ------------------------------------------ | ------------------------------------------------------------------ |
| `object({ table, adjust })`                | `r.implementObject({ table, fields: (t) => ({ ... }) })`           |
| `query({ table })`                         | `r.implementQuery({ table })`                                      |
| `query({ findMany, findFirst })`           | `r.queryField` with your own resolver, or an ability               |
| `schemaBuilder.queryFields(...)`           | `r.queryField(name, { type, args, resolve })`                      |
| `resolve: (query, root, args, ctx) => ...` | `resolve: ({ parent, args, context, guarded }) => ...`             |
| `whereArg`, `orderArg`                     | part of `r.implementQuery`                                         |
| `enum_`                                    | enums are added automatically, `r.enumType` for your own           |
| `.then(assertFindFirstExists)`             | `guarded.posts.findFirstOrThrow(...)`                              |
| `.then(assertFirstEntryExists)`            | `guarded.posts.updateOne(...)` or `deleteOne(...)`                 |
| `mapNullFieldsToUndefined(args)`           | gone, arguments a client left out are missing, `null` stays `null` |
| `db.transaction(...)`                      | `transaction(async ({ guarded, tx }) => ...)` from the resolver    |
| `pubsub({ table }).updated(id)`            | not needed after `guarded`, `r.updated(table, [id])` otherwise     |

## Options and server

| Before                       | Now                                                                            |
| ---------------------------- | ------------------------------------------------------------------------------ |
| `createServer(createYoga())` | `serve({ fetch: r.handle })`, see the [README](./README.md#running-the-server) |
| `createSofa()`               | the `rest: true` option                                                        |
| `search: { enabled: true }`  | `search: true`                                                                 |
| `cors: { origin }`           | `cors: { origins: [...] }`                                                     |
| `armorConfig`                | `limits`                                                                       |
| `otel: { enabled: true }`    | `otel: { tracer }`, or `otel: {}` for the global one                           |
| variables in traces and logs | only in development or with `includeVariables`                                 |
| `resolveRelationalRules`     | gone, not needed anymore                                                       |
| options rumble does not know | an error                                                                       |

The messages of errors you throw as a `RumbleError` now reach the client. All other errors stay hidden.

## Client

| Before                                       | Now                                                                               |
| -------------------------------------------- | --------------------------------------------------------------------------------- |
| `clientCreator({ outputPath, apiUrl })`      | `r.clientCreator({ outputPath, apiUrl })`                                         |
| `client.liveQuery.users(...)`                | `client.subscribe.users(...)`                                                     |
| one client for everything, also on servers   | `createClient()` per request on servers, `client.reset()` after a login or logout |
| `nativeDateExchange` in your own urql client | remove it, dates are converted automatically                                      |

## Your api

Generate your client again. If you have clients or queries written by hand, these changes affect them:

| Before                                   | Now                                                                              |
| ---------------------------------------- | -------------------------------------------------------------------------------- |
| `where: { status: DRAFT }` for enums     | `where: { status: { eq: DRAFT } }`                                               |
| `Float` for a `numeric` column           | `Decimal`, which is text (`"19.90"`). Use `mode: "number"` to keep the `Float`   |
| `ID` for texts whose name ends with "id" | `String`, only primary and foreign keys are an `ID`                              |
| three nested lists without a `limit`     | refused, give them a `limit` or raise `limits.maxRows`                           |
| answers over 32 MiB                      | refused, ask for less or raise `limits.maxResponseBytes`                         |
| REST: `GET` queries, `POST` mutations    | `GET` or `QUERY` queries, mutations use the method their name starts with        |
| webhooks contain the GraphQL result      | it is in the `payload`, see [the REST example](./example/typescript/src/rest.ts) |
| webhooks to any url, unsigned            | only to public https urls, and signed                                            |
| `POST /webhook/{id}`                     | gone, start another webhook instead                                              |
