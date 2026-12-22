# Where the old test suite went

Every file of the old `test/src` (the suite of rumble 0.x on Pothos and
Yoga, removed with that code) either has a counterpart here or tests
something the engine no longer has.

| Old file                                                               | Here                                                                    |
| ---------------------------------------------------------------------- | ----------------------------------------------------------------------- |
| same name (basic-functionality, abilities, filters, ...)               | same name                                                               |
| client*.test.ts                                                        | client/                                                                 |
| abilityBuilder                                                         | abilityBuilder (rules through results; drizzle `where` shapes are gone) |
| armor, cors                                                            | http                                                                    |
| phoneNumber, scalarHelpers                                             | scalars, personName, emailAddress                                       |
| schemaConstellations, enumArrayWhere, utilities (type mapping)         | columnTypes                                                             |
| primaryKeyDbName, viewsWithoutPrimaryKey                               | schemaShapes                                                            |
| search.postgres, searchColumns                                         | search                                                                  |
| resolveRules, statementSize, statementSize.postgres, sqlWhereRelations | relationalRules (a read is one statement now)                           |
| telemetry, tracing, telemetryUniformity                                | telemetry (see below)                                                   |
| liveQueryArgs                                                          | subscriptionStatements                                                  |
| types/*.test-d.ts                                                      | types/ (checked by `bun run typecheck`, not by `bun test`)              |

Not ported, because the engine has no such code:

- customQueryHandlers: custom findMany/findFirst handlers (dropped: resolvers use `db` tools or Drizzle with `abilities.<table>.sql()`)
- mergeFilters, sanitizeFilterValue, unrestrictedFilterShape, distinctValuesFromSQLType: helpers for drizzle `where` objects
- protoMapper: null-prototype rows from drizzle
- preload: empty

## Telemetry

The old helpers (`attributeValue`, `resolveVariables`, `traceCorrelationFields`,
`buildTracedExecute`, ...) are gone: the engine reports spans and
`lib/ts/telemetry.ts` maps them to OpenTelemetry and log lines.
`telemetry.test.ts` tests those hooks on their own ("telemetry hooks") and
through the engine on every transport. Old assertions that no longer apply:

- primitives, null, NaN, Infinity as attribute values: variables come from
  JSON, so there is no NaN or Infinity; null variables are left out.
  Bigints and circular values can only come from a redactor (ported, failing).
- homogeneous arrays kept as arrays: the engine JSON-encodes every list
  variable (`'["a","b"]'`), asserted as such.
- `trace_flags` as two hex digits (`"01"`): the logger gets the raw number
  (`1`, `0` when unsampled), asserted as such.
- a child logger carrying the trace ids (`logger.child`): `RumbleLogger` has
  no `child`; the ids are fields of the one log line.
- a start log line ("graphql execute start"), "established" for
  subscriptions, `event_count`, logs per failed subscription event and
  "threw" lines: one line per finished operation now ("graphql execute
  completed/failed", "graphql subscription completed/failed").
- `duration_ms`: now `durationMs`.
- `graphql.operation.name` `"anonymous"`: the attribute is left out.
- `errorsAlreadyReported` / `markErrorsReported`: the engine reports each
  failure once by construction; "a REST failure is reported once" covers it.
- REST failures before execution reported by an error handler ("rest request
  failed"): they answer 4xx and report nothing.
- event spans only for failed subscription events, linked as new roots:
  every run of a query subscription gets a `graphql.subscribe.event` child;
  subscription fields report on their `graphql.subscribe` span only.
- "ability and resolver logs are trace correlated": there are no such log
  lines, only spans (children of the operation span, asserted).
- execute/subscribe handed back unwrapped without telemetry, `isAsyncIterable`,
  `wrapSubscriptionIterator`: no such wrappers; "nothing is reported without
  otel and logger" and "none without an enabled sink" cover it.

## Types

`types/api-types.test-d.ts` checks the server API as it is now (typed
`fields` filters instead of drizzle `where` objects); `pubsub()`,
`query({ findMany })`, `schemaBuilder`, `ctx.abilities.merge` and
`$inferContext` are gone. The client tests run against `makeSubscription`
where they used `makeLiveQuery` (removed in 94c66c2).

## Query subscription statements

`liveQueryArgs` guarded against the guarded `where` being written back into
memoized arguments. `subscriptionStatements.test.ts` asserts the same
outcome for query subscriptions: every run sends the first run's statement.
Count queries have no subscription twin, so its count case is gone.

## App-shaped fixtures

`fixtures/conference.test.ts` is new: a conference app shaped like CHASE
(deep per-row rules, a conference following one query subscription, servers linked by
query subscriptions with a machine token, a server-rendered page of operations).
