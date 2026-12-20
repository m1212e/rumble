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
| telemetry, tracing, telemetryUniformity                                | telemetry                                                               |

Not ported, because the engine has no such code:

- customQueryHandlers: custom findMany/findFirst handlers (dropped: resolvers use `db` tools or Drizzle with `abilities.<table>.sql()`)
- mergeFilters, sanitizeFilterValue, unrestrictedFilterShape, distinctValuesFromSQLType: helpers for drizzle `where` objects
- protoMapper: null-prototype rows from drizzle
- preload: empty

## App-shaped fixtures

`fixtures/conference.test.ts` is new: a conference app shaped like CHASE
(deep per-row rules, a conference following one query subscription, servers linked by
query subscriptions with a machine token, a server-rendered page of operations).
