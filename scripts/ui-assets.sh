#!/usr/bin/env bash
# Vendors the browser UIs rumble serves with `apiDocs` (GraphiQL and the
# Scalar API reference), gzipped, so pages load nothing from a CDN.
# Bump the versions here and run it again to update them.
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=lib/crates/rumble/assets
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
(cd "$TMP" && npm pack --silent @scalar/api-reference@1.89.0 graphiql@3.9.0 react@18.3.1 react-dom@18.3.1 >/dev/null)
for f in "$TMP"/*.tgz; do mkdir -p "${f%.tgz}" && tar xzf "$f" -C "${f%.tgz}"; done
pack() { gzip -9 -n -c "$1" > "$OUT/$2.gz"; }
pack "$TMP"/scalar-api-reference-*/package/dist/browser/standalone.js scalar.js
pack "$TMP"/graphiql-*/package/graphiql.min.js graphiql.js
pack "$TMP"/graphiql-*/package/graphiql.min.css graphiql.css
pack "$TMP"/react-1*/package/umd/react.production.min.js react.js
pack "$TMP"/react-dom-*/package/umd/react-dom.production.min.js react-dom.js
ls -l "$OUT"
