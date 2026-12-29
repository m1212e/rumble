# TypeScript example

A small blog api with users, posts and comments. [main.ts](./src/main.ts) builds it from start to end, every other file shows one topic in detail.

You need [bun](https://bun.sh) and docker. In the root of this repository, run:

```sh
bun install
bun run build:wasm                     # builds the engine, needs rust
bun run dev:docker                     # starts postgres, keep it running
bun run dev:example:typescript:setup   # creates the tables and fills them
bun run dev:example:typescript         # starts main.ts
```

Then visit http://localhost:3000/graphql.

To start one of the others, run e.g. `bun src/search.ts` in this folder. All of them use port 3000, so run one at a time. The exception is [client.ts](./src/client.ts), which needs `main.ts` running next to it.
