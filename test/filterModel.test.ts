// Random `where` objects against the same condition in plain SQL. A list holds
// the rows its filter is true for, the negated filter those it is false for, and
// rows it is null for are in neither. Counts, and lists that take a statement
// per level, have to find the same rows.
import { describe, expect, test } from "bun:test";
import { defineRelations, type SQL, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { type Random, random, SEED } from "./random";

const mood = pg.pgEnum("mood", ["sad", "ok", "happy"]);

const owners = pg.pgTable("owners", {
  id: pg.text().primaryKey(),
  level: pg.integer(),
  active: pg.boolean(),
  blob: pg.bytea(),
});

const things = pg.pgTable("things", {
  id: pg.integer().primaryKey(),
  ownerId: pg.text("owner_id"),
  size: pg.integer(),
  total: pg.bigint({ mode: "number" }),
  price: pg.numeric({ precision: 8, scale: 2 }),
  ratio: pg.doublePrecision(),
  name: pg.text(),
  code: pg.varchar({ length: 10 }).notNull(),
  done: pg.boolean(),
  at: pg.timestamp(),
  day: pg.date(),
  mood: mood(),
  tags: pg.text().array(),
  nums: pg.integer().array(),
  blob: pg.bytea(),
});

const relations = defineRelations({ owners, things }, (r) => ({
  owners: {
    things: r.many.things({ from: r.owners.id, to: r.things.ownerId }),
  },
  things: {
    owner: r.one.owners({ from: r.things.ownerId, to: r.owners.id }),
  },
}));

const DDL = `
  create type mood as enum ('sad', 'ok', 'happy');
  create table owners (id text primary key, level integer, active boolean, blob bytea);
  create table things (
    id integer primary key, owner_id text, size integer, total bigint, price numeric(8, 2),
    ratio double precision, name text, code varchar(10) not null, done boolean, at timestamp,
    day date, mood mood, tags text[], nums integer[], blob bytea
  );
`;

type Column = {
  /**
   * The SQL type its values are cast to.
   */
  type: string;

  /**
   * The values rows and filters take, few enough to meet.
   */
  values: unknown[];
  ops: string[];
};

const EQUAL = ["eq", "ne", "in", "notIn"];
const ORDERED = ["gt", "gte", "lt", "lte"];
const TEXT = ["like", "ilike", "notLike", "notIlike"];
const ARRAY = ["eq", "ne", "arrayContains", "arrayContained", "arrayOverlaps"];
const WORDS = ["", "a", "ab", "Ab", "a%", "a_b", "b\\", "é"];
const PATTERNS = ["a%", "%b", "a_", "%", "a\\%", "A%", "%\\_%", "_"];

const column = (type: string, values: unknown[], ops: string[]): Column => ({
  type,
  values,
  ops,
});

const COLUMNS: Record<string, Record<string, Column>> = {
  owners: {
    level: column("integer", [1, 2, 3], [...EQUAL, ...ORDERED]),
    active: column("boolean", [true, false], EQUAL),
  },
  things: {
    size: column("integer", [-2, 0, 1, 2, 3], [...EQUAL, ...ORDERED]),
    total: column("bigint", [0, 7, 5_000_000_000], [...EQUAL, ...ORDERED]),
    price: column("numeric", [0, 0.1, 1.25, 10, 99.99], [...EQUAL, ...ORDERED]),
    ratio: column("float8", [0.1, 0.5, 2.5], [...EQUAL, ...ORDERED]),
    name: column("text", WORDS, [...EQUAL, ...ORDERED, ...TEXT]),
    code: column("varchar", WORDS, [...EQUAL, ...TEXT]),
    done: column("boolean", [true, false], EQUAL),
    at: column(
      "timestamp",
      ["2024-01-01T00:00:00.000Z", "2024-01-01T00:00:00.001Z"],
      [...EQUAL, ...ORDERED],
    ),
    day: column("date", ["2024-02-28", "2024-02-29"], [...EQUAL, ...ORDERED]),
    mood: column("mood", ["sad", "ok", "happy"], EQUAL),
    tags: column("text[]", [[], ["x"], ["x", "y"], ["y", "x"], ["z"]], ARRAY),
    nums: column("integer[]", [[], [1], [1, 2], [2, 2]], ARRAY),
  },
};

const OPERATORS: Record<string, string> = {
  eq: "=",
  ne: "<>",
  gt: ">",
  gte: ">=",
  lt: "<",
  lte: "<=",
  like: "like",
  ilike: "ilike",
  notLike: "not like",
  notIlike: "not ilike",
  arrayContains: "@>",
  arrayContained: "<@",
  arrayOverlaps: "&&",
};

type Where = Record<string, any>;

/**
 * A random condition of one column. `once` holds the columns that were compared
 * already, when a filter may compare each of them once at most.
 */
function columnFilter(
  rand: Random,
  name: string,
  { values, ops }: Column,
  once?: Set<string>,
  depth = 0,
): Where {
  const nested = () =>
    columnFilter(rand, name, { type: "", values, ops }, once, depth + 1);

  if (depth < 2 && rand.chance(0.3)) {
    return rand.pick([
      () => ({ NOT: nested() }),
      () => ({ AND: [nested(), nested()] }),
      () => ({ OR: [nested(), nested()] }),
    ])();
  }

  const filter: Where = {};
  for (let i = rand.int(1, 2); i > 0; i--) {
    const open = once?.has(name) ? [] : ops;
    const op = rand.pick([...open, "isNull", "isNotNull"]);
    if (op.includes("Null")) {
      filter[op] = rand.chance(0.7);
      continue;
    }

    once?.add(name);
    filter[op] =
      op === "in" || op === "notIn"
        ? rand.some(values)
        : op.toLowerCase().includes("like")
          ? rand.pick(PATTERNS)
          : rand.pick(
              // counts have their own test for empty lists
              once ? values.filter((v) => !Array.isArray(v) || v[0]) : values,
            );
  }

  return filter;
}

/**
 * A random `where` for rows of `table`.
 */
function randomWhere(
  rand: Random,
  table: string,
  once?: Set<string>,
  depth = 0,
): Where {
  const nested = () => randomWhere(rand, table, once, depth + 1);
  const where: Where = {};
  for (let i = rand.int(1, 2); i > 0; i--) {
    const kind = depth < 3 ? rand.int(0, 9) : 9;
    if (kind === 0) {
      where.NOT = nested();
    } else if (kind === 1) {
      where.AND = [nested(), nested()];
    } else if (kind === 2) {
      where.OR = [nested(), nested()];
    } else if (kind === 3) {
      const [relation, target] =
        table === "things" ? ["owner", "owners"] : ["things", "things"];

      where[relation!] = randomWhere(rand, target!, once, depth + 1);
    } else {
      const name = rand.pick(Object.keys(COLUMNS[table]!));
      const column = COLUMNS[table]![name]!;
      where[name] = columnFilter(rand, `${table}.${name}`, column, once);
    }
  }

  return where;
}

const every = (parts: SQL[]) =>
  parts.length ? sql`(${sql.join(parts, sql` and `)})` : sql`true`;

const some = (parts: SQL[]) =>
  parts.length ? sql`(${sql.join(parts, sql` or `)})` : sql`false`;

/**
 * The condition of one column in SQL.
 */
function columnSql(ref: SQL, type: string, filter: Where): SQL {
  const nested = (f: Where) => columnSql(ref, type, f);
  const value = (v: unknown) =>
    Array.isArray(v)
      ? sql`${`{${v.join(",")}}`}::${sql.raw(type)}`
      : sql`${v}::${sql.raw(type)}`;

  const list = (vs: unknown[]) => sql.join(vs.map(value), sql`, `);

  return every(
    Object.entries(filter).map(([op, v]) => {
      switch (op) {
        case "AND":
          return every(v.map(nested));
        case "OR":
          return some(v.map(nested));
        case "NOT":
          return sql`(not ${nested(v)})`;
        case "isNull":
          return v ? sql`${ref} is null` : sql`${ref} is not null`;
        case "isNotNull":
          return v ? sql`${ref} is not null` : sql`${ref} is null`;
        case "in":
          return v.length ? sql`${ref} in (${list(v)})` : sql`false`;
        case "notIn":
          return v.length ? sql`${ref} not in (${list(v)})` : sql`true`;
        case "like":
        case "ilike":
        case "notLike":
        case "notIlike":
          return sql`${ref} ${sql.raw(OPERATORS[op]!)} ${v}`;
        default:
          return sql`${ref} ${sql.raw(OPERATORS[op]!)} ${value(v)}`;
      }
    }),
  );
}

/**
 * `where` in SQL, for the row of `table` under the name `alias`.
 */
function whereSql(table: string, alias: string, where: Where): SQL {
  const nested = (w: Where) => whereSql(table, alias, w);
  const related = `${alias}_`;
  const from = (target: string, on: string, w: Where) =>
    sql`exists (select 1 from ${sql.raw(`${target} ${related} where ${on}`)} and ${whereSql(target, related, w)})`;

  return every(
    Object.entries(where).map(([key, v]) => {
      switch (key) {
        case "AND":
          return every(v.map(nested));
        case "OR":
          return some(v.map(nested));
        case "NOT":
          return sql`(not ${nested(v)})`;
        case "owner":
          return from("owners", `${related}.id = ${alias}.owner_id`, v);
        case "things":
          return from("things", `${related}.owner_id = ${alias}.id`, v);
        default:
          return columnSql(
            sql.raw(`${alias}.${key}`),
            COLUMNS[table]![key]!.type,
            v,
          );
      }
    }),
  );
}

async function setup() {
  const db = await makeDBForTest(DDL, relations);
  const rand = random();
  const value = ({ values }: Column) =>
    rand.chance(0.25) ? null : rand.pick(values);

  const row = (table: string) =>
    Object.fromEntries(
      Object.entries(COLUMNS[table]!).map(([name, c]) => [name, value(c)]),
    );

  await db
    .insert(owners)
    .values(
      Array.from({ length: 8 }, (_, i) => ({ id: `o${i}`, ...row("owners") })),
    );

  await db.insert(things).values(
    Array.from({ length: 60 }, (_, i) => {
      const { at, price, ...rest } = row("things") as any;
      return {
        ...rest,
        id: i,
        ownerId: rand.chance(0.2) ? null : `o${rand.int(0, 7)}`,
        code: rand.pick(WORDS),
        at: at && new Date(at),
        price: price?.toString(),
      };
    }),
  );

  const r = await rumble({
    db,
    limits: { maxAliases: null, maxComplexity: null, maxDepth: null },
  });

  for (const table of ["owners", "things"] as const) {
    r.abilities[table].allow("read");
    r.implementObject({ table });
    r.implementQuery({ table });
    r.implementCount({ table });
  }

  return { db, r, rand };
}

/**
 * The ways to ask for the rows of a filter. The planner has no statement for a
 * query with a `blob`, so that one is read level by level.
 */
const WAYS = {
  list: (table: string, where: string) =>
    `${table}(where: ${where}, orderBy: { id: asc }) { id }`,
  levels: (table: string, where: string) =>
    `${table}(where: ${where}, orderBy: { id: asc }) { id blob }`,
  count: (table: string, where: string) => `${table}Count(where: ${where})`,
};

type Way = keyof typeof WAYS;

describe("where", async () => {
  const { db, r, rand } = await setup();

  /**
   * For each filter: the rows SQL finds it true, false and null for.
   */
  const bySql = async (table: string, filters: Where[]) => {
    const columns = filters.map(
      (where, i) => sql`${whereSql(table, "t", where)} as ${sql.raw(`p${i}`)}`,
    );

    const { rows } = await db.execute<Record<string, any>>(
      sql`select id, ${sql.join(columns, sql`, `)} from ${sql.raw(table)} t order by id`,
    );

    return filters.map((_, i) => {
      const ids = (answer: boolean | null) =>
        rows.filter((row) => row[`p${i}`] === answer).map((r) => String(r.id));

      return { yes: ids(true), no: ids(false), unknown: ids(null) };
    });
  };

  /**
   * What the API answers for each filter and for its negation.
   */
  const byApi = async (
    table: string,
    type: string,
    filters: Where[],
    ways: Way[],
  ) => {
    const variables = Object.fromEntries(filters.map((w, i) => [`w${i}`, w]));
    const params = filters.map((_, i) => `$w${i}: ${type}WhereInputArgument`);
    const fields = filters.flatMap((_, i) =>
      ways.flatMap((way) => [
        `yes_${way}_${i}: ${WAYS[way](table, `$w${i}`)}`,
        `no_${way}_${i}: ${WAYS[way](table, `{ NOT: $w${i} }`)}`,
      ]),
    );

    const query = `query (${params.join(", ")}) { ${fields.join("\n")} }`;
    const { data, errors } = await r.execute({ query, variables }, {});
    if (errors) {
      throw new Error(
        `seed ${SEED}: ${JSON.stringify(errors)} for ${JSON.stringify(filters)}`,
      );
    }

    return data;
  };

  /**
   * Compares 120 random filters, given by `makeWhere`, on each of the ways.
   */
  const compare = async (
    table: string,
    type: string,
    ways: Way[],
    makeWhere: () => Where,
  ) => {
    // filters with rows inside and outside, and filters that are null for some
    const seen = { telling: 0, withUnknown: 0 };

    for (let batch = 0; batch < 6; batch++) {
      const filters = Array.from({ length: 20 }, makeWhere);
      const expected = await bySql(table, filters);
      const data = await byApi(table, type, filters, ways);

      for (const [i, where] of filters.entries()) {
        const { yes, no, unknown } = expected[i]!;
        seen.telling += yes.length && no.length + unknown.length ? 1 : 0;
        seen.withUnknown += unknown.length ? 1 : 0;

        for (const way of ways) {
          for (const [side, rows] of Object.entries({ yes, no })) {
            const answer = data[`${side}_${way}_${i}`];
            const wanted = way === "count" ? rows.length : rows;
            const actual =
              way === "count" ? answer : answer.map((row: any) => row.id);

            if (!Bun.deepEquals(actual, wanted)) {
              throw new Error(
                `seed ${SEED}, ${way} of ${table} where ${side === "no" ? "NOT " : ""}${JSON.stringify(where)}\n` +
                  `expected: ${wanted}\nactual:   ${actual}`,
              );
            }
          }
        }
      }
    }

    return seen;
  };

  test.each([
    ["things", "Thing"],
    ["owners", "Owner"],
  ])(
    "a list of %s has the rows SQL finds",
    async (table, type) => {
      const seen = await compare(table, type, ["list"], () =>
        randomWhere(rand, table),
      );

      expect(seen.telling).toBeGreaterThan(25);
      expect(seen.withUnknown).toBeGreaterThan(5);
    },
    30_000,
  );

  test.each([
    ["things", "Thing"],
    ["owners", "Owner"],
  ])(
    "counts of %s and reads by level find the same rows",
    async (table, type) => {
      const seen = await compare(table, type, ["count", "levels"], () =>
        randomWhere(rand, table, new Set()),
      );

      expect(seen.telling).toBeGreaterThan(25);
      expect(seen.withUnknown).toBeGreaterThan(20);
    },
  );

  /**
   * The rows with a filter, as a list and as a count.
   */
  const listAndCount = async (where: string) => {
    const { data, errors } = await r.execute(
      {
        query: `{ things(where: ${where}) { id } thingsCount(where: ${where}) }`,
      },
      {},
    );

    expect(errors).toBeUndefined();
    return { list: data.things.length, count: data.thingsCount };
  };

  // The count takes the part in brackets for false, also where `size` is null.
  test.failing("a count leaves out nulls when a filter contradicts itself", async () => {
    const { list, count } = await listAndCount(
      "{ NOT: { size: { AND: [{ eq: 1 }, { ne: 1 }] } } }",
    );

    expect(count).toBe(list);
  });

  // The count takes the condition for true, also where the array is null.
  test.failing("a count leaves out null arrays when all others contain the empty list", async () => {
    const { list, count } = await listAndCount(
      "{ nums: { arrayContains: [] } }",
    );

    expect(count).toBe(list);
  });

  // The statement of the count compares an array with a record, which Postgres
  // refuses. The list works.
  test.failing("rows with one of two arrays can be counted", async () => {
    const { list, count } = await listAndCount(
      '{ tags: { OR: [{ eq: ["x"] }, { eq: ["z"] }] } }',
    );

    expect(count).toBe(list);
  });
});
