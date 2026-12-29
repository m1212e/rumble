#!/usr/bin/env bash
# Bundles worker.ts for workerd and asks it for users over GraphQL and REST.
# Needs DATABASE_URL (a seeded schema, see below).
set -euo pipefail
cd "$(dirname "$0")"
# pg requires Node built-ins at runtime; workerd's createRequire serves them
bun build worker.ts --target=browser --conditions=workerd --format=esm \
  --external '*.wasm' --external 'node:*' --external 'cloudflare:*' \
  --external events --external crypto --external net --external tls --external stream --external util \
  --external util/types --external dns --external fs --external path --external string_decoder --external buffer \
  --banner 'import { createRequire } from "node:module"; globalThis.require = createRequire("/");' \
  --outfile out/worker.js >/dev/null
DATABASE_URL="${DATABASE_URL:-postgresql://postgres:postgres@localhost:5432/postgres}"
psql "$DATABASE_URL" -q -c "drop schema if exists rumble_workerd cascade; create schema rumble_workerd;
  create table rumble_workerd.users_table (id text primary key, \"firstName\" text, \"lastName\" text, email text not null);
  create table rumble_workerd.posts_table (id text primary key, title text, text text, \"ownerId\" text);
  insert into rumble_workerd.users_table values ('u1', 'Ada', 'Lovelace', 'ada@example.com');"
export DATABASE_URL="${DATABASE_URL}?options=-c%20search_path%3Drumble_workerd"
# the binary itself: killing `bunx` would leave the server running, and the
# next run would talk to that one
WORKERD=$(node -p 'require("workerd").default')
"$WORKERD" serve config.capnp --experimental >out/workerd.log 2>&1 &
PID=$!
trap 'kill $PID' EXIT
for _ in $(seq 50); do curl -s localhost:8787 >/dev/null && break; sleep 0.1; done
kill -0 $PID || { cat out/workerd.log; exit 1; }
curl -s --fail-with-body -X POST localhost:8787/graphql -H 'content-type: application/json' -d '{"query":"{ users { firstName } }"}'
echo
curl -s --fail-with-body localhost:8787/api/user/u1
echo
curl -s --fail-with-body -X QUERY localhost:8787/api/users -H 'content-type: application/json' -d '{"limit":1}'
echo
