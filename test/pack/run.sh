#!/usr/bin/env bash
# Packs the package as npm would publish it, installs the tarball into a
# fresh project, runs a query with plain Node (no TypeScript), once as it is and
# once bundled, and type-checks a consumer. Needs DATABASE_URL (default: local Postgres).
set -euo pipefail
cd "$(dirname "$0")/../.."
bun run build >/dev/null
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
TARBALL=$(npm pack --pack-destination "$WORK" --silent)
cp test/pack/app.mjs test/pack/app.ts "$WORK/"
cd "$WORK"
cat > package.json <<JSON
{ "name": "pack-smoke", "private": true, "type": "module" }
JSON
npm install --silent --no-audit --no-fund "./$TARBALL" drizzle-orm@1.0.0-rc.6 graphql pg srvx crossws @types/pg typescript@5 esbuild @types/node@22 >/dev/null
NODE_ENV=development node app.mjs

# bundled into the app's code, as SvelteKit does: the engine comes from the
# installed package, and without one the error says what to do
npx esbuild app.mjs --bundle --platform=node --format=esm --outfile=out/server/app.js --log-level=error \
  --external:graphql --external:pg --external:crossws --external:drizzle-orm
NODE_ENV=development node out/server/app.js
mv node_modules/@m1212e/rumble "$WORK/rumble-away"
if MESSAGE=$(node out/server/app.js 2>&1) || ! grep -q "Install the package where the app runs" <<<"$MESSAGE"; then
  echo "expected a hint that the package is missing, got: $MESSAGE"
  exit 1
fi
mv "$WORK/rumble-away" node_modules/@m1212e/rumble

# a job that only throws the error class starts no engine: it runs without the
# wasm file, bundled or not
cat > job.mjs <<JS
import { RumbleError } from "@m1212e/rumble/error";
if (new RumbleError("no", { code: "FORBIDDEN" }).code !== "FORBIDDEN") process.exit(1);
JS
npx esbuild job.mjs --bundle --platform=node --format=esm --outfile=out/job.js --log-level=error
mv node_modules/@m1212e/rumble/lib/wasm "$WORK/wasm-away"
node job.mjs
mv "$WORK/wasm-away" node_modules/@m1212e/rumble/lib/wasm
mv node_modules/@m1212e/rumble "$WORK/rumble-away"
node out/job.js
mv "$WORK/rumble-away" node_modules/@m1212e/rumble
echo "bundled ok"

npx tsc --noEmit --strict --module nodenext --moduleResolution nodenext --skipLibCheck --types node app.ts
npx tsc --declaration --emitDeclarationOnly --outDir types --strict --module nodenext --moduleResolution nodenext --skipLibCheck --types node app.ts
echo "types ok"
