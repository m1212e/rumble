// Damages valid requests to every endpoint at random and prints what was wrong
// with the answers. The first argument is the seed.
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../../lib/ts";
import { makeDBForTest } from "../db/db";
import { random } from "../random";

const { int, pick, chance } = random(Number(process.argv[2]));

const author = pg.pgTable("author", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
});

const book = pg.pgTable("book", {
  id: pg.integer().primaryKey(),
  title: pg.text().notNull(),
  pages: pg.integer(),
  inPrint: pg.boolean(),
  authorId: pg.text().notNull(),
});

const relations = defineRelations({ author, book }, (r) => ({
  author: { books: r.many.book({ from: r.author.id, to: r.book.authorId }) },
  book: {
    author: r.one.author({
      from: r.book.authorId,
      to: r.author.id,
      optional: false,
    }),
  },
}));

const db = await makeDBForTest(
  `
  create extension if not exists pg_trgm schema public;
  create table author (id text primary key, name text not null);
  create table book (id integer primary key, title text not null, pages integer,
    "inPrint" boolean, "authorId" text not null);
  insert into author values ('a1', 'Ursula');
  insert into book values (1, 'The Dispossessed', 387, true, 'a1');
  `,
  relations,
);

const internalErrors: string[] = [];
const mutatedBy: string[] = [];

const r = await rumble({
  db,
  apiDocs: false,
  rest: { webhooks: { allowAnyTarget: true, send: async () => {} } },
  mcp: true,
  search: true,
  cors: { origins: ["https://app.example"], credentials: true },
  context: (request) => ({ method: request.method }),
  onError: (message) => internalErrors.push(message),
});

r.abilities.author.allow("read");
r.abilities.book.allow("read");
r.implementObject({ table: "author" });
r.implementObject({ table: "book" });
r.implementQuery({ table: "author" });
r.implementQuery({ table: "book" });
r.implementCount({ table: "book" });
r.mutationField("touch", {
  type: "Boolean",
  args: { id: "ID", note: { type: "String", nullable: true } },
  resolve: ({ context }) => {
    mutatedBy.push(context.method);
    return true;
  },
});

type Message = {
  method: string;
  url: string;
  headers: Record<string, string>;
  body?: any;
};

const JSON_TYPE = { "content-type": "application/json" };

const LIST = `query List($where: BookWhereInputArgument, $limit: Int) {
  books(where: $where, limit: $limit) { id title author { name } }
}`;

const variables = {
  where: {
    pages: { gt: 5 },
    OR: [{ inPrint: { eq: true } }, { id: { in: ["1"] } }],
  },
  limit: 3,
};

const params = (values: Record<string, unknown>) =>
  new URLSearchParams(
    Object.entries(values).map(([name, value]) => [
      name,
      typeof value === "string" ? value : JSON.stringify(value),
    ]),
  );

const graphql = (query: string, more: object = {}, headers = {}): Message => ({
  method: "POST",
  url: "/graphql",
  headers: { ...JSON_TYPE, ...headers },
  body: { query, ...more },
});

const rpc = (method: string, params: object, headers = {}): Message => ({
  method: "POST",
  url: "/mcp",
  headers: { ...JSON_TYPE, ...headers },
  body: { jsonrpc: "2.0", id: 7, method, params },
});

const VALID: Message[] = [
  graphql(
    LIST,
    { variables, operationName: "List", extensions: {} },
    { accept: "application/graphql-response+json" },
  ),
  graphql(
    `mutation ($id: ID!, $note: String) { touch(id: $id, note: $note) }`,
    { variables: { id: "1", note: "x" } },
  ),
  graphql(
    `query A { ...F } fragment F on Query { b: books(orderBy: { title: desc })
      { ... on Book { title @include(if: true) } } }`,
  ),
  graphql(
    `subscription { book(id: "1") { title } }`,
    {},
    { accept: "text/event-stream" },
  ),
  {
    ...graphql(
      `{ book(id: "1") { title author { books { id } } } booksCount }`,
    ),
    method: "QUERY",
  },
  {
    method: "GET",
    url: `/graphql?${params({ query: LIST, variables, operationName: "List" })}`,
    headers: { accept: "application/json" },
  },
  { method: "GET", url: `/api/books?${params(variables)}`, headers: {} },
  { method: "GET", url: "/api/book/1", headers: {} },
  { method: "GET", url: "/api/author/a1", headers: {} },
  {
    method: "QUERY",
    url: "/api/books",
    headers: JSON_TYPE,
    body: { ...variables, search: { term: "dispossessed", fields: ["title"] } },
  },
  {
    method: "POST",
    url: "/api/touch",
    headers: JSON_TYPE,
    body: { id: "1", note: "x" },
  },
  {
    method: "POST",
    url: "/api/webhook",
    headers: JSON_TYPE,
    body: {
      subscription: "book",
      variables: { id: "1" },
      url: "http://hook.example/x",
    },
  },
  rpc("initialize", {
    protocolVersion: "2025-11-25",
    capabilities: {},
    clientInfo: { name: "test", version: "1" },
  }),
  rpc("tools/list", {}),
  rpc("tools/call", { name: "books", arguments: variables }),
  rpc("tools/call", { name: "book", arguments: { id: "1" } }),
  rpc("resources/read", { uri: "rumble://book/1" }),
  rpc(
    "tools/call",
    {
      name: "booksCount",
      arguments: {},
      _meta: { "io.modelcontextprotocol/protocolVersion": "2026-07-28" },
    },
    {
      "mcp-protocol-version": "2026-07-28",
      "mcp-method": "tools/call",
      "mcp-name": "booksCount",
    },
  ),
];

/**
 * A value that is wrong nearly everywhere. NUL characters are missing: Postgres
 * takes none in text, and hostileInput.test.ts covers them.
 */
const oddValue = (): unknown =>
  pick([
    () => pick([null, true, false, "", " ", "x", "1", "null", "👻", "%"]),
    () => pick(["\ud800", "'; --", "$where", "x".repeat(300)]),
    () => pick([0, -1, 1.5, 2 ** 31, 2 ** 53, -(2 ** 63), 1e308]),
    () => pick([[], {}, [[]], "x".repeat(20_000)]),
    () => [oddValue()],
    () => ({ [pick(["a", "eq", "query", "__proto__", "type"])]: oddValue() }),
    () => JSON.parse(`${"[".repeat(40)}1${"]".repeat(40)}`),
  ])();

const NAMES =
  `query mutation subscription fragment on books book author title id
  touch where limit AND eq true null __typename __schema include skip if F
  Book Query Nothing`.split(/\s+/);

const SYMBOLS = ["{", "}", "(", ")", "[", "]", ":", "$", "@", "!", "...", '"'];

/**
 * A GraphQL document with one token dropped, doubled, moved or replaced.
 */
function damagedDocument(text: string) {
  const tokens: string[] = text.match(/\.\.\.|\w+|"[^"]*"|\S/g) ?? [];
  const at = int(0, tokens.length - 1);
  const other = pick([
    () => pick(NAMES),
    () => pick(SYMBOLS),
    () => pick(["1", "-1.5", "99999999999", '"x"', '"""x"""', "#", "é"]),
  ])();

  pick([
    () => tokens.splice(at, 1),
    () => tokens.splice(at, 0, tokens[at]!),
    () => tokens.splice(at, 0, other),
    () => tokens.splice(at, 1, other),
    () => tokens.push(...tokens.splice(at, int(1, 6))),
  ])();

  return tokens.join(" ");
}

/**
 * A copy of a JSON value with one part of it replaced, dropped, added or
 * wrapped in a list.
 */
function damaged(value: any): unknown {
  if (typeof value === "string" && value.includes("{") && chance(0.7)) {
    return damagedDocument(value);
  }

  if (value === null || typeof value !== "object" || chance(0.2)) {
    return chance(0.2) ? [value] : oddValue();
  }

  const copy = Array.isArray(value) ? [...value] : { ...value };
  const key = pick([...Object.keys(copy), pick(["extra", "id", "0"])]);
  if (chance(0.15)) {
    delete copy[key];
  } else {
    copy[key] = key in copy ? damaged(copy[key]) : oddValue();
  }

  return copy;
}

const encode = (text: string) => [...new TextEncoder().encode(text)];

/**
 * Cut off, with a part twice, or with bytes that are no UTF-8 or no JSON.
 */
function damagedBytes(bytes: number[]) {
  const at = int(0, bytes.length);
  const [before, after] = [bytes.slice(0, at), bytes.slice(at)];
  const other = pick([[0xff], [0xc3], [0xed, 0xa0, 0x80], encode('"'), [0x0a]]);
  return pick([
    before,
    [...before, ...other, ...after],
    [...before, ...other, ...after.slice(1)],
    [...bytes, ...after],
    [...encode("\uFEFF"), ...bytes],
  ]);
}

function damagedUrl(url: string) {
  const at = int(1, url.length);
  const odd = pick(["%", "%zz", "%ff", "%C3", "&", "=", "+", "/", "?"]);
  const more = pick(["limit=x", "limit=", "where=5&where=6", "=", "id=2"]);
  const segment = pick(["", "nope", "%2e%2e%2fx", "-1", "1e3", "__proto__"]);
  return pick([
    url.slice(0, at),
    `${url.slice(0, at)}${odd}${url.slice(at)}`,
    `${url}${url.includes("?") ? "&" : "?"}${more}`,
    url.replace(/[^/]*$/, segment),
  ]);
}

const HEADERS: Record<string, string[]> = {
  accept: ["", "*/*", "text/event-stream", "text/html", "a;q=x", "é"],
  "accept-encoding": ["gzip;q=x", "gzip;q=-1", ",,,", "*;q=0.1", "gzip"],
  authorization: ["Bearer", "Basic %%%", "é"],
  "content-length": ["-1", "1e9", "0", "99999999999999999999999", "x"],
  "content-type": [
    "",
    "application/json; charset=utf-16",
    "text/plain; a=application/json",
    "application/x-www-form-urlencoded",
    "multipart/form-data; boundary=x",
  ],
  "mcp-method": ["tools/list", "=?base64?*?="],
  "mcp-name": ["=?base64?/w==?=", "=?base64?", "books"],
  "mcp-protocol-version": ["2026-07-28", "1", "é"],
  origin: ["null", "https://evil.example", "https://app.example", "x"],
};

const METHODS = ["GET", "POST", "QUERY", "PUT", "DELETE", "HEAD", "OPTIONS"];

/**
 * `valid` as a request with one to three kinds of damage.
 */
function hostile(valid: Message) {
  const message = { ...valid, headers: { ...valid.headers } };
  let bytes: number[] | undefined;
  for (let i = int(1, 3); i > 0; i--) {
    const kind = pick([
      "body",
      "body",
      "body",
      "bytes",
      "url",
      "header",
      "method",
    ]);
    if (kind === "body" && message.body !== undefined) {
      message.body = damaged(message.body) ?? null;
    } else if (kind === "bytes" && message.body !== undefined) {
      bytes = damagedBytes(encode(JSON.stringify(message.body)));
    } else if (kind === "url") {
      message.url = damagedUrl(message.url);
    } else if (kind === "header") {
      const name = pick(Object.keys(HEADERS));
      message.headers[name] = pick(HEADERS[name]!);
    } else if (kind === "method") {
      message.method = pick(METHODS);
    }
  }

  return request(message, bytes);
}

function request({ method, url, headers, body }: Message, bytes?: number[]) {
  const sent =
    bytes ?? (body === undefined ? [] : encode(JSON.stringify(body)));
  const text = new TextDecoder().decode(new Uint8Array(sent)).slice(0, 1500);
  return {
    shown: `${method} ${url} ${JSON.stringify(headers)} ${text}`,
    request: new Request(`http://localhost${url}`, {
      method,
      headers,
      body: ["GET", "HEAD"].includes(method) ? undefined : new Uint8Array(sent),
    }),
  };
}

const STATUSES = [200, 202, 204, 400, 403, 404, 405, 406, 413, 415, 429];

/**
 * Traces of our code or of the database.
 */
const INTERNALS =
  /panicked|unreachable|wasm|\.rs\b|\.ts:\d|\/home\/|node_modules|toasty|\bselect\b.*\bfrom\b|syntax error at or near|does not exist|internal:/i;

/**
 * Whether a JSON answer has the form its endpoint promises.
 */
function wellFormed(path: string, status: number, json: any) {
  const errors = (list: any) =>
    Array.isArray(list) && list.length > 0 && list.every((e) => e.message);

  if (json?.jsonrpc) {
    const { result, error } = json;
    return result ? !error : Number.isInteger(error.code) && error.message;
  }

  if (status !== 200) {
    return errors(json.errors);
  }

  const graphql = path.startsWith("/graphql");
  return !graphql || ("data" in json && (!json.errors || errors(json.errors)));
}

/**
 * What is wrong with an answer, if anything.
 */
async function problem({ method, url }: Request, response: Response) {
  const { status, headers } = response;
  const type = headers.get("content-type") ?? "";
  const { pathname } = new URL(url);

  let text: string;
  if (type.startsWith("text/event-stream")) {
    const reader = response.body!.getReader();
    const opening = new TextDecoder().decode((await reader.read()).value);
    text = new TextDecoder().decode((await reader.read()).value);
    await reader.cancel();
    if (opening !== ":\n\n") {
      return "no comment first";
    }

    if (!/^(event: (next|complete)\n)?data:/.test(text)) {
      return "no event";
    }
  } else {
    const bytes = await response.bytes();
    const zipped = headers.get("content-encoding") === "gzip";
    text = new TextDecoder().decode(zipped ? Bun.gunzipSync(bytes) : bytes);
    const json = type.includes("json") && text !== "";
    if (json && !wellFormed(pathname, status, JSON.parse(text))) {
      return "a malformed answer";
    }
  }

  if (!STATUSES.includes(status)) {
    return "an unfitting status";
  }

  if (headers.get("x-content-type-options") !== "nosniff") {
    return "no nosniff";
  }

  if (INTERNALS.test(text)) {
    return "internals in the answer";
  }

  if (mutatedBy.some((by) => by !== "POST")) {
    return `a mutation over ${method}`;
  }

  const internal = internalErrors.splice(0);
  return internal.length > 0 ? `an internal error (${internal})` : undefined;
}

const failures: string[] = [];
const statuses: Record<number, number> = {};

/**
 * Notes an ordinary request that isn't answered as it should be.
 */
async function checkOrdinary(after: string) {
  const response = await r.handle(request(VALID[0]!).request);
  const answer = await response.json();
  const books = [
    { id: "1", title: "The Dispossessed", author: { name: "Ursula" } },
  ];

  if (!Bun.deepEquals(answer, { data: { books } })) {
    failures.push(
      `${JSON.stringify(answer)} for a valid request after ${after}`,
    );
  }
}

for (const message of VALID) {
  const response = await r.handle(request(message).request);
  await response.body?.cancel();
  if (response.status !== 200) {
    failures.push(`${response.status} for ${request(message).shown}`);
  }
}

for (let i = 0; i < 900 && failures.length < 3; i++) {
  const { request, shown } = hostile(VALID[i % VALID.length]!);
  try {
    const response = await r.handle(request);
    statuses[response.status] = (statuses[response.status] ?? 0) + 1;
    const found = await problem(request, response);
    if (found) {
      failures.push(`${found}, status ${response.status}, for ${shown}`);
    }
  } catch (error) {
    failures.push(`${error} for ${shown}`);
  }

  if (i % 30 === 0) {
    await checkOrdinary(shown);
  }
}

await checkOrdinary("all of them");
r.close();
console.log(
  JSON.stringify({ failures, statuses, mutations: mutatedBy.length }),
);
process.exit(0);
