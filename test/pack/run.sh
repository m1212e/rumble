#!/usr/bin/env bash
# Packs the package as npm would publish it, installs the tarball into a
# fresh project and runs a query with plain Node (no TypeScript, no bundler)
# and type-checks a consumer. Needs DATABASE_URL (default: local Postgres).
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
npm install --silent --no-audit --no-fund "./$TARBALL" drizzle-orm@1.0.0-rc.6 graphql pg srvx crossws @types/pg typescript@5 @types/node@22 >/dev/null
NODE_ENV=development node app.mjs
npx tsc --noEmit --strict --module nodenext --moduleResolution nodenext --skipLibCheck --types node app.ts
npx tsc --declaration --emitDeclarationOnly --outDir types --strict --module nodenext --moduleResolution nodenext --skipLibCheck --types node app.ts
echo "types ok"
