# Contributing

## Building and testing

```sh
bun install
bun run build:wasm                     # the engine as wasm into lib/wasm (needs rustup)
bun run dev:docker                     # Postgres, which the tests need (or set DATABASE_URL)
bun test
bun run test:rust
bun run typecheck && bun run test:workerd
bun run test:pack                      # packs the package and uses it in plain Node
bun run test:crates                    # packs the Rust crates and builds them from their packages
bun run bench                          # request benchmarks against Postgres
bun run lint                           # TypeScript style
cargo fmt --all                        # Rust style, the pre-commit hook runs it
bun run lint:rust                      # rustfmt and Clippy, as CI and the pre-push hook run them
```

Run `bun install` before `cargo build`, as the crate compiles in GraphiQL and
Scalar from `node_modules`. To update them, bump their version in `package.json`
and build again. The files they need are listed in
`lib/crates/rumble/ui-assets.json`.

## Releasing

```sh
npm version 1.2.3                      # sets the version of the package and the crates, commits and tags
git push --follow-tags
```

The tag starts the release workflow, which publishes to npm and to crates.io
(`rumble-derive` and `rumble-graphql`). `bun run test:crates` builds the
crates as they would be published, without publishing them.

## Writing docs

The README is for people who use rumble: what it can do and how to use it, as
short as possible. Everything else a user may want to do goes into the
[examples](example/typescript), with comments and as code that runs. How rumble
works inside belongs here or into the comments of the code.

## How it works

One engine, written in Rust on [Toasty](https://github.com/tokio-rs/toasty),
serves rumble for TypeScript (compiled to wasm) and for Rust. It builds the
GraphQL schema, resolves abilities, runs the queries and speaks HTTP, SSE,
WebSockets, REST and MCP.

A read is one SQL statement per root field, with the abilities, column masks and
limits inside of it. If an application level filter sits on a table between two
others, it takes one query per relation level instead, and the trace has a
`rumble.plan.fallback` span.

Tables made at runtime (`runtime-schema`, only in Rust) may be too many for one
GraphQL schema, which would take seconds to build and gigabytes to keep. So
rumble keeps a directory of their names, and builds a small engine for the
tables that a request names, with the models it needs. What the app set up is
copied into each. Engines for the same tables are kept and share their
connections, pubsub and transactions. The app's rule is asked before the engine
is chosen, so what the caller may not read is not in it. When a table changes,
the engines with it are dropped, and their subscriptions end with
`SCHEMA_CHANGED`. Which names a request has is read with the parser of its protocol
(`runtime_schema/names.rs`), and nothing in a value counts: one name too many costs
little, one missing would make a table unknown. Grants have the names in the
database, as people can change those that comments give.

Entities are in no table, and have no directory either. rumble asks the app to
describe the names that stand where a query does, and then those that their
relations lead to. The small engine is kept under what the app said, so a changed
entity has another one and nobody needs to tell of it.

| Path                       | What it is                                                             |
| -------------------------- | ---------------------------------------------------------------------- |
| `lib/crates/rumble`        | The engine and the Rust API (crate `rumble-graphql`, in code `rumble`) |
| `lib/crates/rumble-derive` | The derives of the Rust API                                            |
| `lib/crates/rumble-wasm`   | The engine for JavaScript, with a driver on top of a JS client         |
| `lib/ts`                   | The TypeScript package (`@m1212e/rumble`) on top of the wasm build     |
| `example`                  | The examples                                                           |

Every Rust module starts with a comment saying what it does:

| Part                   | Engine (`lib/crates/rumble/src/engine`)                                                    | Rust API (`lib/crates/rumble/src/api`)   | TypeScript (`lib/ts`)                   |
| ---------------------- | ------------------------------------------------------------------------------------------ | ---------------------------------------- | --------------------------------------- |
| Setup and options      | `builder.rs`, `instance.rs`                                                                | `setup.rs`, `instance.rs`                | `index.ts` (the API), `options.ts`      |
| Models                 | `meta.rs`, `meta/`                                                                         | Toasty models                            | `catalog.ts` (from Drizzle)             |
| Abilities and filters  | `abilities/`, `filter/`, `where_input.rs`                                                  | `abilities.rs`                           | `types/abilities.ts`, `types/schema.ts` |
| GraphQL schema         | `graphql/`, `types.rs`, `scalars/`                                                         | `models.rs`, `fields.rs`, `signature.rs` | `types/graphql.ts`, `types/fields.ts`   |
| Reading and writing    | `plan/` (one statement per read), `loader/`, `batch.rs`, `heavy.rs`, `tx/`                 | `guarded.rs`, `resolve.rs`               | `tools.ts`, `transaction.ts`            |
| Transports             | `http/`, `rest/`, `mcp/`, `document/`, `ws.rs`, `webhook/`, `ui.rs`                        | `axum.rs`, `tower.rs`                    | `transport.ts`                          |
| Tables made at runtime | `catalog.rs`, `abilities/` (`JointRule`)                                                   | `runtime_schema/`                        |                                         |
| Query subscriptions    | `graphql/subscription.rs`, `subscriptions.rs`, `multiplex.rs`, `pubsub/`, `change_feed.rs` | `pubsub/` (Postgres, Redis)              | `pubsub.ts`                             |

Everything only JavaScript needs is in `lib/crates/rumble-wasm`, whose modules
mirror the TypeScript side. The engine's `catalog.rs` turns the Drizzle schema, or
tables made at runtime, into Toasty models. The engine knows nothing about wasm;
only its tests (`tests/engine_*.rs`) describe their models as JSON for the catalog. Builds
for wasm leave out the Rust API and its dependencies.

## Guidelines

### What belongs where

1. **Libraries before code of our own.** This holds above all for GraphQL,
   protocols and data formats. If a library can't do something, compare the
   alternatives (a setting, another library, a fix upstream) before writing it
   here, and say in a comment why it is here.
2. **`src/engine` holds only what both languages need**, and uses nothing of
   `src/api`, which has what only Rust apps need. What only TypeScript needs is
   in `rumble-wasm`, and the macros are in `rumble-derive`, because Rust allows
   derives only in a crate of their own.
3. **Rust does the work.** TypeScript keeps the types derived from the Drizzle
   schema and the code that has to touch Drizzle or a JS library. Its other
   types are generated from the Rust structs. Both APIs use the same names and
   behave the same.
4. **Nothing twice.** Make a helper `pub(crate)` or `pub` and use it, instead of
   copying it to another module or crate.

### How code looks

5. **Readability comes first.** A function is a few named steps, returns early
   and stays below 60 lines. A file has one topic. If its opening comment needs
   an "and", it may be two files.
6. **Names and types say what they mean.** No `Inner` or `data`, enums where a
   text has a fixed set of values, and a small type where a tuple needs an
   explanation.
7. **Every field has a reason.** Fields that belong together are a struct. A
   field that doesn't explain itself has a comment of one sentence.
8. **No code in reserve.** Unused code, wrappers that only pass things on and
   options nobody asked for go. Breaking changes are fine when they make things
   simpler; the commit message lists them under "Breaking".

### How it behaves

9. **Easy to use.** Good defaults, named parameters in TypeScript, and nothing
   has to be said twice.
10. **Mistakes show early**, when the schema is built if possible. What is
    ignored silently may have been meant as a restriction.
11. **A fixed bug has a test** that fails without the fix.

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
- Models can only be added before a database is connected, and each connects for
  itself: `runtime_schema/pool.rs` lends connections to all of them, and
  `runtime_schema/build.rs` adds the way back from a table made at runtime to the
  fields of a derived model.
- Toasty spawns a task per connection, so the wasm build pumps a tokio runtime
  from the JS event loop (`lib/crates/rumble-wasm/src/runtime.rs`).
