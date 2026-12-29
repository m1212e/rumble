// Which requests are valid GraphQL, judged by graphql-js: it checks random
// documents and variables against the same schema.
import { beforeAll, describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import {
  buildSchema,
  type GraphQLSchema,
  getOperationAST,
  getVariableValues,
  parse,
  validate,
} from "graphql";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { type Random, random, SEED } from "./random";

const genre = pg.pgEnum("genre", ["novel", "essay"]);

const author = pg.pgTable("author", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
});

const book = pg.pgTable("book", {
  id: pg.integer().primaryKey(),
  title: pg.text().notNull(),
  subtitle: pg.text(),
  genre: genre(),
  pages: pg.integer(),
  authorId: pg.text().notNull(),
});

const relations = defineRelations({ author, book, genre }, (r) => ({
  author: { books: r.many.book({ from: r.author.id, to: r.book.authorId }) },
  book: {
    author: r.one.author({
      from: r.book.authorId,
      to: r.author.id,
      optional: false,
    }),
  },
}));

const DDL = `
  create type genre as enum ('novel', 'essay');
  create table author (id text primary key, name text not null);
  create table book (id integer primary key, title text not null, subtitle text,
    genre genre, pages integer, "authorId" text not null);
  insert into author values ('a1', 'Ursula');
  insert into book values
    (1, 'The Dispossessed', 'An Ambiguous Utopia', 'novel', 387, 'a1'),
    (2, 'No Time to Spare', null, 'essay', 215, 'a1');
`;

async function setup() {
  const db = await makeDBForTest(DDL, relations);

  // with introspection, and without the limits on size and depth
  const limits = {
    maxDepth: null,
    maxComplexity: null,
    maxAliases: null,
    maxDocumentBytes: null,
  };

  const r = await rumble({ db, apiDocs: true, exposeErrors: true, limits });
  r.abilities.author.allow("read");
  r.abilities.book.allow(["read", "update"]);
  r.implementObject({ table: "author" });
  const Book = r.implementObject({ table: "book" });
  r.implementQuery({ table: "author" });
  r.implementQuery({ table: "book" });

  const received: unknown[] = [];
  r.queryField("add", {
    type: "Int",
    args: {
      a: "Int",
      b: { type: "Int", nullable: true },
      list: { type: ["Int"], nullable: true },
    },
    resolve: ({ args }) => {
      received.push(args);
      return 0;
    },
  });

  r.mutationField("retitle", {
    type: Book,
    args: { id: "ID", subtitle: "String" },
    resolve: ({ args, guarded }) => {
      received.push(args);
      return guarded.book.updateOne({
        where: { id: Number(args.id) },
        set: { subtitle: args.subtitle },
      });
    },
  });

  return { r, received };
}

let api: Awaited<ReturnType<typeof setup>>;
let schema: GraphQLSchema;
beforeAll(async () => {
  api = await setup();
  schema = buildSchema(api.r.sdl());
});

/**
 * Why graphql-js refuses a request, if it does.
 */
function refusal(query: string, variables: Record<string, unknown>) {
  try {
    const document = parse(query);
    const [error] = validate(schema, document);
    if (error) {
      return error.message;
    }

    const operation = getOperationAST(document);
    if (!operation) {
      return "no single operation";
    }

    const { errors } = getVariableValues(
      schema,
      operation.variableDefinitions ?? [],
      variables,
    );

    return errors?.[0]?.message;
  } catch (error) {
    return (error as Error).message;
  }
}

type Operation = { query: string; variables: Record<string, any> };

const VALID: Operation[] = [
  {
    query: `query ($where: BookWhereInputArgument, $limit: Int = 3, $by: BookOrderInputArgument) {
      books(where: $where, limit: $limit, orderBy: $by) { id author { books { title } } }
    }`,
    variables: {
      where: { pages: { gt: 5 }, OR: [{ id: { in: ["1"] } }] },
      limit: 3,
      by: { id: "asc" },
    },
  },
  {
    query: `query A { ...F } fragment F on Query {
      b: books(orderBy: { title: desc }) { ... on Book { title @include(if: true) genre } }
    }`,
    variables: {},
  },
  {
    query: `query ($a: Int!, $b: Int, $list: [Int!]) { add(a: $a, b: $b, list: $list) }`,
    variables: { a: 1, b: 2, list: [3] },
  },
  {
    query: `mutation ($id: ID!) { retitle(id: $id, subtitle: "x") { id subtitle } }`,
    variables: { id: "1" },
  },
  {
    query: `query B($i: Boolean!) {
      ... @include(if: $i) { books(where: { genre: { eq: novel } }) { id @skip(if: $i) title } }
      author(id: "a1") { ... on Author { name } books(limit: 1) { id } __typename }
    }`,
    variables: { i: true },
  },
  {
    query: `{ a: book(id: 1) { id ...X } b: book(id: 2) { ...X } }
      fragment X on Book { title author { id } }`,
    variables: {},
  },
  {
    query: `{ __schema { queryType { name } } __type(name: "Book") {
      fields { name type { kind ofType { name } } } } }`,
    variables: {},
  },
];

const NAMES = `query mutation fragment on books book author title id name where
  limit orderBy OR eq in true false null __typename include if F X Book Author
  Query Int String ID novel desc genre pages add a b list retitle i`.split(
  /\s+/,
);

const TOKENS = `{ } ( ) [ ] : $ @ ... = 1 -1.5 "x" "1" [1] {} null`.split(" ");

/**
 * The document with one or two tokens dropped, doubled or replaced.
 */
function damagedQuery(query: string, { int, pick, chance }: Random) {
  const tokens = query.match(/\.\.\.|\w+!?|\]!|"[^"]*"|\S/g)!;
  for (let i = int(1, 2); i > 0; i--) {
    const at = int(0, tokens.length - 1);
    const name = /^\w/.test(tokens[at]!) && chance(0.7);
    const other = pick(name ? NAMES : TOKENS);
    pick([
      () => tokens.splice(at, 1),
      () => tokens.splice(at, 1, other),
      () => tokens.splice(at, 1, other),
      () => tokens.splice(at, 0, tokens[at]!),
    ])();
  }

  // rumble takes no white space inside a type, see below
  return tokens
    .join(" ")
    .replace(/ !/g, "!")
    .replace(/\[ (\w+!?) \]/g, "[$1]");
}

/**
 * The variables with one value dropped, added or replaced.
 */
function damagedVariables(value: any, values: Random): any {
  const { pick, chance } = values;
  const odd = () =>
    pick([
      null,
      1,
      -1.5,
      "x",
      "1",
      true,
      "novel",
      [1],
      ["1"],
      [null],
      { eq: 1 },
    ]);

  if (value === null || typeof value !== "object") {
    return odd();
  }

  const copy = Array.isArray(value) ? [...value] : { ...value };
  const key = pick([...Object.keys(copy), "0"]);
  if (chance(0.2)) {
    delete copy[key];
  } else {
    copy[key] = key in copy ? damagedVariables(copy[key], values) : odd();
  }

  return copy;
}

/**
 * What rumble gets wrong: requests that graphql-js refuses for one of these
 * reasons run. Each has a failing test below or in hostileInput.test.ts.
 */
const KNOWN =
  /used in position expecting|to be an object|not to be null|"\$i" .* to be provided/;

/**
 * Documents the two don't compare on: only graphql-js knows empty selections
 * and descriptions, and rumble ignores what follows a `__typename`.
 */
const SKIPPED = /\{ \}|" (\$|query|mutation|fragment|\{)|__typename [({]/;

test("random documents and variables run when graphql-js finds them valid, and only then", async () => {
  const values = random();
  let valid = 0;
  let refused = 0;
  for (let i = 0; i < 1000; i++) {
    let { query, variables } = values.pick(VALID);
    if (values.chance(0.6)) {
      query = damagedQuery(query, values);
    } else {
      variables = damagedVariables(variables, values);
    }

    const expected = refusal(query, variables);
    if (KNOWN.test(expected ?? "") || SKIPPED.test(query)) {
      continue;
    }

    const { errors } = await api.r.execute({ query, variables }, {});

    // an error of a field has a path, one of the request has none
    const got = errors?.find((error) => !error.path)?.message;
    if (!got !== !expected) {
      const sent = `${query} with ${JSON.stringify(variables)}`;
      throw new Error(
        `seed ${SEED}: graphql-js says "${expected ?? "valid"}", rumble says "${got ?? "valid"}" for ${sent}`,
      );
    }

    valid += expected ? 0 : 1;
    refused += expected ? 1 : 0;
  }

  expect(valid).toBeGreaterThan(100);
  expect(refused).toBeGreaterThan(400);
}, 20_000);

describe("a required argument", () => {
  const send = async (query: string, variables = {}) => {
    api.received.length = 0;
    const { errors } = await api.r.execute({ query, variables }, {});
    return { refused: errors !== undefined, received: [...api.received] };
  };

  const missing = { refused: true, received: [] };

  test("can't be left out or null", async () => {
    expect(await send(`mutation { retitle(id: 1) { id } }`)).toEqual(missing);
    expect(
      await send(`mutation { retitle(id: 1, subtitle: null) { id } }`),
    ).toEqual(missing);

    const query = `mutation ($text: String!) { retitle(id: 1, subtitle: $text) { id } }`;
    expect(await send(query)).toEqual(missing);
    expect(await send(query, { text: null })).toEqual(missing);
    expect(await send(query, { text: "x" })).toEqual({
      refused: false,
      received: [{ id: "1", subtitle: "x" }],
    });
  });

  // The declared type of a variable is never compared with the argument's. A
  // variable that may be null fits a required argument, and when it is left
  // out, the resolver gets null and this mutation clears the column.
  test("doesn't take a variable that may be null", async () => {
    const query = `mutation ($text: String) { retitle(id: 1, subtitle: $text) { id } }`;
    expect(await send(query)).toEqual(missing);
  });
});

describe("a variable", () => {
  const add = (type: string, a: unknown) =>
    api.r.execute(
      { query: `query ($a: ${type}) { add(a: $a) }`, variables: { a } },
      {},
    );

  test("of the largest and the smallest Int arrives as it is", async () => {
    api.received.length = 0;
    for (const a of [2 ** 31 - 1, -(2 ** 31)]) {
      expect(await add("Int!", a)).toEqual({ data: { add: 0 } });
    }

    expect(api.received).toEqual([{ a: 2147483647 }, { a: -2147483648 }]);
  });

  // GraphQL's Int has 32 bits and other values are request errors. The resolver
  // gets these, and a column of 32 bits refuses them later.
  test("beyond the 32 bits of an Int is refused", async () => {
    api.received.length = 0;
    for (const a of [2 ** 31, -(2 ** 31) - 1]) {
      await add("Int!", a);
    }

    expect(api.received).toEqual([]);
  });

  // It counts as false instead, so the client misses a part of the data
  // without an error.
  test("that a directive needs can't be left out", async () => {
    const query = `query ($more: Boolean!) {
      book(id: 1) { id title @include(if: $more) }
    }`;

    const { errors } = await api.r.execute({ query, variables: {} }, {});
    expect(errors).toHaveLength(1);
  });

  // Directives on `__typename` are skipped by the check for unused variables,
  // which then refuses the request.
  test("may be used by a directive on `__typename` only", async () => {
    const query = `query ($more: Boolean!) {
      book(id: 1) { id __typename @include(if: $more) }
    }`;

    const variables = { more: true };
    expect(await api.r.execute({ query, variables }, {})).toEqual({
      data: { book: { id: "1", __typename: "Book" } },
    });
  });

  test("may be used in a selection that is skipped", async () => {
    const query = `query ($full: Boolean!, $names: Boolean!) {
      book(id: 1) @include(if: $full) { id __typename @include(if: $names) }
      author(id: "a1") { id ...Name @include(if: $full) }
    }
    fragment Name on Author { ... { name __typename @skip(if: $names) } }`;

    const variables = { full: false, names: true };
    expect(await api.r.execute({ query, variables }, {})).toEqual({
      data: { author: { id: "a1" } },
    });
  });

  test("has to be used somewhere", async () => {
    const query = "query ($names: Boolean) { book(id: 1) { id } }";
    const { errors } = await api.r.execute({ query, variables: {} }, {});
    expect(errors?.[0]?.message).toContain('"$names" is not used');
  });
});
