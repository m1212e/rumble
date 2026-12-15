# Engine spike

Can one Rust engine, built on Toasty, serve rumble's reads for both Rust and
TypeScript, with TypeScript loading it as wasm? This spike says yes, with a
latency cost and a few Toasty gaps listed below.

## What is here

| Path | What it is |
| --- | --- |
| `crates/rumble-engine` | The engine: catalog to Toasty models, filter builder, abilities, `find_many` with filtered includes |
| `crates/rumble-wasm` | wasm bindings, a Toasty `Driver` backed by a JS client, and the runtime pump |
| `spike/host.ts` | The TypeScript side: `f.post.author.name.eq(...)` proxy, `abilityBuilder`, `findMany` |
| `spike/smoke.ts` | End-to-end check against Postgres |
| `spike/bench.ts`, `crates/rumble-engine/examples/bench.rs` | Latency comparison |

## Running it

```sh
psql "$DATABASE_URL" -f spike/schema.sql          # 100 users, 2,000 posts
cargo test -p rumble-engine                       # native, needs DATABASE_URL
./build-wasm.sh                                   # needs wasm-bindgen-cli 0.2.130
cd spike && bun install
node --experimental-strip-types smoke.ts          # also runs under bun
node --experimental-strip-types bench.ts
cargo run --release -p rumble-engine --example bench
```

## Results

Median latency over 300 runs, local Postgres 16, one connection, Node 22.

| Query | drizzle (today) | wasm engine | native engine |
| --- | --- | --- | --- |
| one post by id | 0.21 ms | 0.68 ms | 0.08 ms |
| 5 posts of a user, author included | 0.74 ms | 1.55 ms | 0.33 ms |
| a user with readable posts included (20) | 0.45 ms | 1.04 ms | 0.34 ms |
| all readable posts (1,340 rows) | 1.09 ms | 4.82 ms | 2.69 ms |

- The wasm build adds about 0.5 ms per query and is about 4.4x slower than
  drizzle on 1,340 rows. Native Toasty is also 2.5x slower than drizzle there,
  so most of the large-result cost is Toasty's value conversion plus our JSON
  step, not only the wasm boundary.
- Size: 3.0 MB wasm (613 KB gzip); `wasm-opt -Oz` takes it to 1.4 MB (495 KB gzip).
- Runs in Node 22, Bun 1.4 and workerd (Cloudflare's runtime, with a stand-in driver).
- async-graphql (dynamic schema) and Juniper both compile for wasm32.

## Findings

1. **Runtime models work.** `toasty_core::schema::app::Model` is plain data, so
   a JSON catalog becomes the same schema `#[derive(Model)]` produces. Toasty
   requires an index on every belongs-to key before a has-many can be queried;
   the catalog adds those as app-level metadata.
2. **Filters need no wire format.** Paths, comparisons, `in`, `ilike`, `any`
   and `and/or/not` build untyped `stmt::Expr` values in Rust; JS holds handles.
   Abilities are an OR of conditions; includes carry their own filter.
3. **Toasty spawns tokio tasks per connection**, so wasm needs a tokio runtime
   that cannot block the JS event loop. `rumble-wasm/src/runtime.rs` pumps a
   current-thread runtime whenever JS calls in or a JS promise settles. It
   works, but it is the most fragile part; an upstream hook for a local
   spawner would remove it.
4. **JS clients send untyped parameters**, so the JS driver appends
   `::int8`, `::text` etc. to each `$n` (tokio-postgres prepares with OIDs).
5. **Filtered belongs-to includes are rejected** by Toasty ("filter the parent
   query instead"). rumble returns `null` for a related row the caller may not
   read, so this needs an upstream change or nullable relations.
6. **Includes cost round trips.** Toasty runs a read with includes as
   `BEGIN`, one query per level, `ROLLBACK`; drizzle sends one lateral JSON
   query. This explains most of the include latency gap.
