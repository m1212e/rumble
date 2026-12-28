import { beforeAll, describe, expect, test } from "bun:test";
import { type Random, random, SEED } from "./random";
import { makeWorld, type TableName } from "./twoWorlds";

// Ada sends the same requests to two databases that differ only in what she may
// not see (`twoWorlds.ts`). A request that gets two answers tells her something
// hidden. An admin sends them too, as a control: he may see everything.

type World = Awaited<ReturnType<typeof makeWorld>>;
type Kind = "id" | "text" | "int" | "bool" | "list";

const model: Record<
  TableName,
  {
    list: string;
    one: string;
    columns: Record<string, Kind>;
    relations: Record<string, { to: TableName; many: boolean }>;
  }
> = {
  team: {
    list: "teams",
    one: "team",
    columns: { id: "id", name: "text", budget: "int" },
    relations: { members: { to: "person", many: true } },
  },
  person: {
    list: "people",
    one: "person",
    columns: {
      id: "id",
      name: "text",
      email: "text",
      salary: "int",
      teamId: "id",
    },
    relations: {
      team: { to: "team", many: false },
      notes: { to: "note", many: true },
      comments: { to: "comment", many: true },
      badges: { to: "badge", many: true },
      vaults: { to: "vault", many: true },
    },
  },
  note: {
    list: "notes",
    one: "note",
    columns: {
      id: "id",
      title: "text",
      body: "text",
      rank: "int",
      tags: "list",
      published: "bool",
      ownerId: "id",
    },
    relations: {
      owner: { to: "person", many: false },
      comments: { to: "comment", many: true },
    },
  },
  comment: {
    list: "comments",
    one: "comment",
    columns: {
      id: "id",
      text: "text",
      score: "int",
      noteId: "id",
      authorId: "id",
    },
    relations: {
      note: { to: "note", many: false },
      author: { to: "person", many: false },
    },
  },
  badge: {
    list: "badges",
    one: "badge",
    columns: { id: "id", label: "text", personId: "id" },
    relations: { person: { to: "person", many: false } },
  },
  vault: {
    list: "vaults",
    one: "vault",
    columns: { id: "id", code: "text", personId: "id" },
    relations: { person: { to: "person", many: false } },
  },
};

/**
 * The columns Ada can't read on every row.
 */
const hidden: Record<TableName, string[]> = {
  team: ["budget"],
  person: ["email", "salary"],
  note: ["body", "tags"],
  comment: ["score", "authorId"],
  badge: [],
  vault: [],
};

/**
 * The tables requests start from, those with more to see more often.
 */
const roots: TableName[] = [
  ...(["note", "note", "note", "person", "person", "person"] as const),
  ...(["comment", "comment", "comment", "team", "badge", "vault"] as const),
];

let a: World;
let b: World;

beforeAll(async () => {
  a = await makeWorld("a");
  b = await makeWorld("b");
});

/**
 * What the column holds in either world, so conditions meet hidden values as
 * often as visible ones.
 */
function valuesOf(table: TableName, column: string): any[] {
  const rows: any[] = [...a.rows[table], ...b.rows[table]];
  const values = rows.flatMap((row) => row[column]);
  return [...new Set(values.filter((value) => value !== null))];
}

function condition(r: Random, table: TableName, column: string) {
  const one = () => r.pick(valuesOf(table, column));
  const several = () => r.some(valuesOf(table, column), 0.4);
  const part = () => `%${r.pick(String(one()).split(" "))}%`;
  const isNull = [() => ({ isNull: true }), () => ({ isNotNull: true })];
  const equal = [
    () => ({ eq: one() }),
    () => ({ ne: one() }),
    () => ({ in: several() }),
    () => ({ notIn: several() }),
    () => ({ NOT: { eq: one() } }),
    ...isNull,
  ];

  const ranges = [
    () => ({ gt: one() }),
    () => ({ lte: one() }),
    () => ({ OR: [{ lt: one() }, { isNull: true }] }),
  ];

  const conditions: Record<Kind, (() => object)[]> = {
    id: equal,
    bool: [() => ({ eq: true }), () => ({ ne: true }), ...isNull],
    int: [...equal, ...ranges],
    text: [
      ...equal,
      ...ranges,
      () => ({ like: part() }),
      () => ({ ilike: part().toUpperCase() }),
      () => ({ notLike: part() }),
    ],
    list: [
      () => ({ arrayContains: [one()] }),
      () => ({ arrayOverlaps: several() }),
      ...isNull,
    ],
  };

  return r.pick(conditions[model[table].columns[column]!])();
}

/**
 * A client's `where`. Counts leave belongs-to relations out: some conditions
 * on them crash the engine there.
 */
function where(
  r: Random,
  table: TableName,
  depth: number,
  belongsTo = true,
): object {
  const { columns, relations } = model[table];
  const reachable = Object.entries(relations).filter(
    ([, relation]) => belongsTo || relation.many,
  );

  const inner = () => where(r, table, depth - 1, belongsTo);
  const onColumn = () => {
    const column = r.pick(Object.keys(columns));
    return { [column]: condition(r, table, column) };
  };

  const onRelation = () => {
    const [name, relation] = r.pick(reachable);
    return { [name]: where(r, relation.to, depth - 1, belongsTo) };
  };

  if (depth === 0) {
    return onColumn();
  }

  return r.pick([
    onColumn,
    onColumn,
    ...(reachable.length > 0 ? [onRelation, onRelation] : []),
    () => ({ ...onColumn(), ...onColumn() }),
    () => ({ NOT: inner() }),
    () => ({ OR: [inner(), inner()] }),
    () => ({ AND: [inner(), inner()] }),
  ])();
}

/**
 * The arguments of a list. The id comes last in every order, so that the order
 * is the same in both worlds.
 */
function listArgs(r: Random, table: TableName) {
  const { columns } = model[table];
  const texts = Object.keys(columns).filter((c) => columns[c] === "text");
  const orderBy: Record<string, string> = {};
  for (const column of r.some(Object.keys(columns), 0.3)) {
    // sorting by a column that only some rows show is refused: ask that seldom
    if (!hidden[table].includes(column) || r.chance(0.1)) {
      orderBy[column] = r.pick(["asc", "desc"]);
    }
  }

  delete orderBy.id;
  orderBy.id = r.pick(["asc", "desc"]);

  return {
    ...(r.chance(0.7) && { where: where(r, table, 2) }),
    ...(r.chance(0.15) && {
      search: {
        term: r.pick(valuesOf(table, r.pick(texts))),
        ...(r.chance(0.5) && { fields: [r.pick(texts)] }),
      },
    }),
    ...(r.chance(0.3) && { limit: r.int(0, 5) }),
    ...(r.chance(0.3) && { offset: r.int(0, 3) }),
    orderBy,
  };
}

/**
 * GraphQL's notation of an argument.
 */
function literal(value: unknown, isEnum = false): string {
  if (Array.isArray(value)) {
    return `[${value.map((item) => literal(item, isEnum)).join(", ")}]`;
  }

  if (typeof value !== "object" || value === null) {
    return isEnum ? String(value) : JSON.stringify(value);
  }

  const fields = Object.entries(value).map(([key, item]) => {
    const names = isEnum || key === "orderBy" || key === "fields";
    return `${key}: ${literal(item, names)}`;
  });

  return `{ ${fields.join(", ")} }`;
}

const call = (name: string, args: object) =>
  Object.keys(args).length > 0
    ? `${name}(${literal(args).slice(2, -2)})`
    : name;

function selection(r: Random, table: TableName, depth: number): string {
  const { columns, relations } = model[table];
  const fields = ["id", ...r.some(Object.keys(columns), 0.6)];
  for (const [name, { to, many }] of Object.entries(relations)) {
    if (depth > 0 && r.chance(0.35)) {
      const args = many
        ? listArgs(r, to)
        : r.chance(0.3)
          ? { where: where(r, to, 1) }
          : {};

      fields.push(`${call(name, args)} ${selection(r, to, depth - 1)}`);
    }
  }

  return `{ ${[...new Set(fields)].join(" ")} }`;
}

type User = "ada" | "admin";

const send = async (
  { r }: World,
  user: User,
  path: string,
  method: string,
  body?: object,
) => {
  const response = await r.handle(
    new Request(`http://localhost${path}`, {
      method,
      headers: { "content-type": "application/json", "x-user": user },
      body: body && JSON.stringify(body),
    }),
  );

  return { status: response.status, body: (await response.json()) as any };
};

const graphql = (world: World, user: User, query: string) =>
  send(world, user, "/graphql", "POST", { query });

const mcp = async (
  world: World,
  user: User,
  method: string,
  params: object,
) => {
  const message = { jsonrpc: "2.0", id: 1, method, params };
  const { status, body } = await send(world, user, "/mcp", "POST", message);
  return { status, ...body };
};

const firstResult = async ({ r }: World, user: User, query: string) => {
  const results = r.subscribe({ query: `subscription ${query}` }, { user });
  const { value } = await results.next();
  await results.return?.();
  return value;
};

type Answer = { ada: unknown; admin: unknown };

/**
 * Sends each request to both worlds, as Ada and as the admin. Throws when Ada
 * gets two answers to one of them. Enough of the requests have to find rows for
 * Ada, and get two answers for the admin.
 */
async function sameForAda<Request>(
  requests: Request[],
  ask: (world: World, user: User, request: Request) => Promise<unknown>,
  hasRows: (answer: string) => boolean = (answer) => answer.includes('"id":'),
) {
  let withRows = 0;
  let differentForAdmin = 0;

  for (const request of requests) {
    const answers = async (world: World): Promise<Answer> => ({
      ada: await ask(world, "ada", request),
      admin: await ask(world, "admin", request),
    });

    const [one, other] = await Promise.all([answers(a), answers(b)]);
    if (!Bun.deepEquals(one.ada, other.ada)) {
      throw new Error(
        [
          `seed ${SEED}: hidden data changes the answer to`,
          JSON.stringify(request),
          JSON.stringify(one.ada),
          JSON.stringify(other.ada),
        ].join("\n"),
      );
    }

    withRows += Number(hasRows(JSON.stringify(one.ada)));
    differentForAdmin += Number(!Bun.deepEquals(one.admin, other.admin));
  }

  expect(withRows).toBeGreaterThan(requests.length * 0.15);
  expect(differentForAdmin).toBeGreaterThan(requests.length * 0.15);
}

/**
 * Related rows come in no order over REST and MCP: this sorts them.
 */
function sorted(value: any, isRoot = true): any {
  if (Array.isArray(value)) {
    const items = value.map((item) => sorted(item, false));
    const text = (item: unknown) => JSON.stringify(item) ?? "";
    return isRoot
      ? items
      : items.toSorted((x, y) => (text(x) < text(y) ? -1 : 1));
  }

  if (typeof value !== "object" || value === null) {
    return value;
  }

  const entries = Object.entries(value);
  return Object.fromEntries(
    entries.map(([key, item]) => [key, sorted(item, false)]),
  );
}

const generate = <T>(n: number, make: (r: Random) => T): T[] => {
  const r = random();
  return Array.from({ length: n }, () => make(r));
};

describe("hidden data changes no answer", () => {
  test("lists with conditions, orders, searches, pages and relations", async () => {
    const queries = generate(250, (r) => {
      const table = r.pick(roots);
      const list = call(model[table].list, listArgs(r, table));
      return `{ ${list} ${selection(r, table, 2)} }`;
    });

    await sameForAda(queries, graphql);
  });

  test("counts", async () => {
    const queries = generate(150, (r) => {
      const table = r.pick(roots);
      const args = { where: where(r, table, 2, false) };
      return `{ ${call(`${model[table].list}Count`, args)} }`;
    });

    const isPositive = (answer: string) => /Count":[1-9]/.test(answer);
    await sameForAda(queries, graphql, isPositive);
  });

  test("the first result of a subscription", async () => {
    const queries = generate(60, (r) => {
      const table = r.pick(roots);
      const list = call(model[table].list, listArgs(r, table));
      return `{ ${list} ${selection(r, table, 1)} }`;
    });

    await sameForAda(queries, firstResult);
  });

  test("lists over REST", async () => {
    const requests = generate(80, (r) => {
      const table = r.pick(roots);
      return { path: `/api/${model[table].list}`, args: listArgs(r, table) };
    });

    await sameForAda(requests, async (world, user, { path, args }) => {
      const { status, body } = await send(world, user, path, "QUERY", args);
      return { status, body: sorted(body) };
    });
  });

  test("lists over MCP", async () => {
    const calls = generate(80, (r) => {
      const table = r.pick(roots);
      return { name: model[table].list, arguments: listArgs(r, table) };
    });

    await sameForAda(calls, async (world, user, params) => {
      const answer = await mcp(world, user, "tools/call", params);
      const { structuredContent, content, isError } = answer.result;
      const text = isError ? content : JSON.parse(content[0].text);
      return { isError, text, rows: sorted(structuredContent?.result) };
    });
  });

  test("single rows by their id, on every way to ask for one", async () => {
    const tables: TableName[] = ["note", "person", "comment", "vault"];
    const rows = tables.flatMap((table) =>
      valuesOf(table, "id").map((id: string) => ({ table, id })),
    );

    await sameForAda(rows, async (world, user, { table, id }) => {
      const args = { id };
      const uri = `rumble://${table}/${id}`;
      const query = `{ ${table}(id: "${id}") { id } }`;

      return {
        graphql: await graphql(world, user, query),
        subscription: await firstResult(world, user, query),
        rest: await send(world, user, `/api/${table}/${id}`, "GET"),
        tool: await mcp(world, user, "tools/call", {
          name: table,
          arguments: args,
        }),
        resource: await mcp(world, user, "resources/read", { uri }),
      };
    });
  });

  // Postgres refuses a pattern that ends in a backslash as soon as a value
  // matches it up to there, and it compares values Ada can't see as well. So
  // "Unexpected error." in place of an empty list tells her how they start.
  test.failing("a pattern that ends in a backslash, on hidden rows", async () => {
    const query = '{ notes(where: { title: { like: "alpha s\\\\" } }) { id } }';
    const [one, other] = [a, b].map((world) => graphql(world, "ada", query));
    expect(await one).toEqual(await other);
  });

  test.failing("a pattern that ends in a backslash, on a hidden column", async () => {
    const pattern = "body secret a\\\\";
    const query = `{ notes(where: { body: { like: "${pattern}" } }) { id } }`;
    const [one, other] = [a, b].map((world) => graphql(world, "ada", query));
    expect(await one).toEqual(await other);
  });
});
