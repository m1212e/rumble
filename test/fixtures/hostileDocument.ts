// Sends the GraphQL document named by the first argument, then an ordinary one,
// and prints both answers. The second argument "lifted" takes away the limits.
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import { Client } from "pg";
import { rumble } from "../../lib/ts";

const book = pg.pgTable("book", {
  id: pg.integer().primaryKey(),
  title: pg.text(),
  authorId: pg.integer(),
});

const author = pg.pgTable("author", { id: pg.integer().primaryKey() });

const db = drizzle({
  client: new Client(),
  relations: defineRelations({ book, author }, (r) => ({
    book: { author: r.one.author({ from: r.book.authorId, to: r.author.id }) },
    author: { books: r.many.book({ from: r.author.id, to: r.book.authorId }) },
  })),
});

const limits =
  process.argv[3] === "lifted"
    ? {
        maxDepth: null,
        maxComplexity: null,
        maxAliases: null,
        maxDirectives: null,
        maxDocumentBytes: null,
      }
    : {};

const r = await rumble({ db, apiDocs: false, limits });

r.abilities.book.allow("read");
r.abilities.author.allow("read");
r.implementObject({ table: "book" });
r.implementObject({ table: "author" });
r.implementQuery({ table: "book" });

const nested = (levels: number, open: string, inner: string, close: string) =>
  open.repeat(levels) + inner + close.repeat(levels);

const doubling = Array.from(
  { length: 30 },
  (_, i) => `fragment F${i} on Book { ...F${i + 1} ...F${i + 1} }`,
).join(" ");

const DOCUMENTS: Record<string, string> = {
  selection: `{ books ${nested(700, "{ author { books ", "{ id }", " } }")} }`,
  list: `{ __typename(a: ${nested(4000, "[", "", "]")}) }`,
  filter: `{ books(where: ${nested(1500, "{ NOT: ", "{}", " }")}) { id } }`,
  unclosed: "{ a ".repeat(2500),
  text: `{ books(where: [""""${"[".repeat(5000)}`,
  type: "query ($ids: [Unknown] = 1) { __typename }",
  fragments: `{ books { ...F0 } } ${doubling} fragment F30 on Book { id }`,
};

const send = (query: string) =>
  r
    .handle(
      new Request("http://localhost/graphql", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ query }),
      }),
    )
    .then(
      (response) => response.json(),
      (error) => ({ crashed: error.message }),
    );

const answer = await send(DOCUMENTS[process.argv[2]!]!);
const next = await send("{ __typename }");
console.log(JSON.stringify({ answer, next }));
process.exit(0);
