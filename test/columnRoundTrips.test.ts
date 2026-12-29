// Awkward values of every Postgres column type on their way through the API and
// `guarded`: stored as Drizzle stores them, read as Drizzle reads them, and
// filtered, compared and sorted as Postgres does it.
import { beforeAll, describe, expect, test } from "bun:test";
import { defineRelations, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { buildSchema } from "graphql";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { answeredByGraphqlJs } from "./graphqlJs";
import { insideResolver } from "./insideResolver";
import { isolated } from "./isolated";
import { random, SEED } from "./random";

// Postgres sorts them as declared
const mood = pg.pgEnum("mood", ["sad", "ok", "HAPPY"]);
const date = (text: string) => new Date(text);

const TEXTS = [
  "",
  " ",
  "null",
  "NULL",
  'a\'b "c" \\ {x,y} $1 %_',
  "\\N\\\\\n\r\t",
  "öß 🦀 e\u0301 \u2028",
  "\u0001\u001f\u007f\ufeff",
];

/**
 * By column: how it is declared, its SQL type and its values.
 */
const COLUMNS: Record<string, [pg.AnyPgColumnBuilder, string, unknown[]]> = {
  small: [pg.smallint(), "smallint", [-32768, 0, 32767]],
  int: [pg.integer(), "integer", [-(2 ** 31), 0, 2 ** 31 - 1]],
  safeBig: [
    pg.bigint({ mode: "number" }),
    "bigint",
    [Number.MIN_SAFE_INTEGER, Number.MAX_SAFE_INTEGER],
  ],
  real: [pg.real(), "real", [0.1, -1.5, 1.1754944e-38]],
  double: [
    pg.doublePrecision(),
    "double precision",
    [5e-324, 0.1, -1.5, Number.MAX_VALUE],
  ],
  price: [pg.numeric(), "numeric", ["1.50", "-0.001", "1000000"]],
  exact: [
    pg.numeric({ precision: 10, scale: 2, mode: "number" }),
    "numeric(10,2)",
    [0, 99999999.99, -0.01],
  ],
  flag: [pg.boolean(), "boolean", [true, false]],
  text: [pg.text(), "text", TEXTS],
  short: [pg.varchar({ length: 3 }), "varchar(3)", ["", "ab ", "🦀🦀🦀"]],
  char: [pg.char({ length: 4 }), "char(4)", ["", "ab", "🦀"]],
  uid: [
    pg.uuid(),
    "uuid",
    [
      "00000000-0000-0000-0000-000000000000",
      "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11",
    ],
  ],
  jsonb: [
    pg.jsonb(),
    "jsonb",
    [{ a: [[], {}, null, "x'\"\\"] }, [], "", "null", 0, false],
  ],
  json: [pg.json(), "json", [{ a: { b: [1.5, "2"] } }, [null], "text", true]],
  at: [
    pg.timestamp({ precision: 3 }),
    "timestamp(3)",
    [
      date("0001-01-01T00:00:00.000Z"),
      date("0099-06-01T12:00:00.000Z"),
      date("1969-12-31T23:59:59.999Z"),
      date("2024-03-31T02:30:00.120Z"),
      date("9999-12-31T23:59:59.999Z"),
    ],
  ],
  atZone: [
    pg.timestamp({ withTimezone: true }),
    "timestamptz",
    [
      date("0001-01-02T00:00:00.000Z"),
      date("0099-06-01T12:00:00.000Z"),
      date("2024-02-29T23:59:59.999Z"),
      date("9999-12-30T00:00:00.000Z"),
    ],
  ],
  atText: [
    pg.timestamp({ mode: "string" }),
    "timestamp",
    ["0099-06-01 12:00:00", "2024-05-01 10:00:00.5", "infinity", "-infinity"],
  ],
  day: [
    pg.date(),
    "date",
    ["0001-01-01", "2024-02-29", "infinity", "-infinity", "0044-03-15 BC"],
  ],
  dayDate: [
    pg.date({ mode: "date" }),
    "date",
    [date("0099-06-01"), date("2024-02-29"), date("9999-12-31")],
  ],
  time: [pg.time(), "time", ["00:00:00", "23:59:59.999999", "24:00:00"]],
  timeZone: [pg.time({ withTimezone: true }), "timetz", ["12:30:00-02:30"]],
  interval: [
    pg.interval(),
    "interval",
    ["00:00:00", "1 mon -2 days +03:04:05.006", "-1 years"],
  ],
  inet: [pg.inet(), "inet", ["::1", "10.0.0.1", "10.0.0.1/8"]],
  cidr: [pg.cidr(), "cidr", ["10.0.0.0/8", "::/0"]],
  mac: [pg.macaddr(), "macaddr", ["08:00:2b:01:02:03"]],
  mac8: [pg.macaddr8(), "macaddr8", ["08:00:2b:01:02:03:04:05"]],
  point: [
    pg.point(),
    "point",
    [
      [0, 0],
      [-1.5, 1e300],
    ],
  ],
  pointXy: [pg.point({ mode: "xy" }), "point", [{ x: -1.5, y: 2 }]],
  line: [pg.line(), "line", [[1, -2, 3.5]]],
  mood: [mood(), "mood", mood.enumValues.slice()],
  bits: [pg.bit({ dimensions: 3 }), "bit(3)", ["000", "101"]],
  ints: [pg.integer().array(), "integer[]", [[], [2 ** 31 - 1, 0, -1]]],
  safeBigs: [
    pg.bigint({ mode: "number" }).array(),
    "bigint[]",
    [[], [Number.MAX_SAFE_INTEGER]],
  ],
  doubles: [pg.doublePrecision().array(), "double precision[]", [[0.1, -1.5]]],
  prices: [pg.numeric().array(), "numeric[]", [["1.50", "0"]]],
  flags: [pg.boolean().array(), "boolean[]", [[], [true, false]]],
  texts: [pg.text().array(), "text[]", [[], [""], TEXTS]],
  uids: [
    pg.uuid().array(),
    "uuid[]",
    [["a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"]],
  ],
  jsonbs: [pg.jsonb().array(), "jsonb[]", [[], [{ a: "x'\"\\{}" }, [1], "t"]]],
  ats: [
    pg.timestamp({ withTimezone: true }).array(),
    "timestamptz[]",
    [[date("0099-06-01T12:00:00.000Z"), date("2024-02-29T23:59:59.999Z")]],
  ],
  days: [pg.date().array(), "date[]", [["2024-02-29", "infinity"]]],
  dayDates: [
    pg.date({ mode: "date" }).array(),
    "date[]",
    [[date("0099-06-01"), date("2024-02-29")]],
  ],
  moods: [mood().array(), "mood[]", [[], mood.enumValues.slice()]],
};

/**
 * Postgres has no `=` for `json` and `point`, and the API shows a `line` as
 * text it doesn't take back.
 */
const NOT_COMPARABLE = ["json", "point", "pointXy", "line"];

const names = Object.keys(COLUMNS);
const cases = names.flatMap((name) =>
  COLUMNS[name]![2].map((value) => ({ name, value })),
);

const things: any = pg.pgTable("things", {
  id: pg.integer().primaryKey(),
  ...Object.fromEntries(names.map((name) => [name, COLUMNS[name]![0]])),
} as any);

const ddl = `
  create type mood as enum ('sad', 'ok', 'HAPPY');
  create table things (id integer primary key,
    ${names.map((name) => `"${name}" ${COLUMNS[name]![1]}`).join(", ")});
`;

describe("awkward values", () => {
  let db: any;
  let r: any;
  let inResolver: ReturnType<typeof insideResolver>;

  const run = async (query: string, variables?: Record<string, unknown>) => {
    const { data, errors } = await r.execute({ query, variables }, {});
    return errors ? { errors: errors.map((e: any) => e.message) } : data;
  };

  const rowsOf = async (query: any): Promise<any[]> =>
    (await db.execute(query)).rows;

  /**
   * One row per value, null in all other columns, and one of nulls only.
   */
  beforeAll(async () => {
    db = await makeDBForTest(
      ddl,
      defineRelations({ things }, () => ({})),
    );
    r = await rumble({ db, defaultLimit: null });
    r.abilities.things.allow(["read", "create"]);
    r.implementObject({ table: "things" });
    r.implementQuery({ table: "things" });
    inResolver = insideResolver(r);

    await db
      .insert(things)
      .values([
        { id: 0 },
        ...cases.map(({ name, value }, i) => ({ id: i + 1, [name]: value })),
      ]);
  });

  test("guarded stores and answers what Drizzle does", async () => {
    const copies: any = pg.pgTable("copies", {
      id: pg.integer().primaryKey(),
      ...Object.fromEntries(names.map((name) => [name, COLUMNS[name]![0]])),
    } as any);

    const own = await makeDBForTest(
      `${ddl} alter table things rename to copies;`,
      defineRelations({ copies }, () => ({})),
    );

    const api: any = await rumble({ db: own });
    api.abilities.copies.allow(["read", "create"]);
    const answers = await insideResolver(api)((guarded) =>
      guarded.copies.insert(
        cases.map(({ name, value }, i) => ({ id: i + 1, [name]: value })),
      ),
    );

    const stored = `select id, to_jsonb(t) - 'id' as row from `;
    const mine: any = await own.execute(
      sql.raw(`${stored} copies t order by id`),
    );
    const drizzles = await rowsOf(
      sql.raw(`${stored} things t where id > 0 order by id`),
    );

    expect(mine.rows).toEqual(drizzles);
    expect(answers).toEqual(
      await db.select().from(things).where(sql`id > 0`).orderBy(things.id),
    );
  });

  test("guarded reads what Drizzle reads", async () => {
    const rows: any = await inResolver((guarded) => guarded.things.findMany());

    rows.sort((a: any, b: any) => a.id - b.id);
    expect(rows).toEqual(await db.select().from(things).orderBy(things.id));
  });

  test("the values of the API fit its schema", async () => {
    // relations are left out, and the test asks a field only once
    const query = `{ things(orderBy: { id: asc }) { id ${names.join(" ")} } }`;
    const data = await run(query);

    expect(data.things).toHaveLength(cases.length + 1);
    expect(answeredByGraphqlJs(r.sdl(), query, data)).toEqual({ data });
  });

  test("a value of the API finds the rows Postgres finds", async () => {
    const wrong: unknown[] = [];

    for (const [i, { name }] of cases.entries()) {
      if (NOT_COMPARABLE.includes(name)) {
        continue;
      }

      const id = i + 1;
      const [row] = (
        await run(`{ things(where: { id: { eq: ${id} } }) { ${name} } }`)
      ).things;

      const found = await run(
        `query ($v: ThingWhereInputArgument) {
          things(where: $v, orderBy: { id: asc }) { id }
        }`,
        { v: { [name]: { eq: row[name] } } },
      );

      const same = await rowsOf(
        sql`select id::text from things where ${sql.identifier(name)} =
          (select ${sql.identifier(name)} from things where id = ${id}) order by things.id`,
      );

      if (!Bun.deepEquals(found.things, same) || same.length === 0) {
        wrong.push({ name, value: row[name], found, same });
      }
    }

    expect(wrong).toEqual([]);
  });

  test("comparing and sorting follow Postgres", async () => {
    const operators = { lt: "<", lte: "<=", gt: ">", gte: ">=", ne: "<>" };
    const schema = buildSchema(r.sdl());
    const inputs = new Proxy({} as Record<string, any>, {
      get: (_, type: string) => (schema.getType(type) as any).getFields(),
    });

    const wrong: unknown[] = [];
    let compared = 0;

    for (const name of names) {
      if (NOT_COMPARABLE.includes(name)) {
        continue;
      }

      const column = sql.identifier(name);
      const ids = cases.flatMap((c, i) => (c.name === name ? [i + 1] : []));
      const rows = `where: { id: { in: [0, ${ids.join(", ")}] } }`;
      const among = sql.raw(`things.id in (0, ${ids.join(", ")})`);
      const sorted = await run(
        `{ asc: things(${rows}, orderBy: { ${name}: asc, id: asc }) { id }
           desc: things(${rows}, orderBy: { ${name}: desc, id: asc }) { id } }`,
      );

      for (const direction of ["asc", "desc"] as const) {
        const expected = await rowsOf(
          sql`select id::text from things where ${among}
            order by ${column} ${sql.raw(direction)}, things.id`,
        );

        if (!Bun.deepEquals(sorted[direction], expected)) {
          wrong.push({ name, direction, sorted: sorted[direction], expected });
        }
      }

      const { type } = inputs.ThingWhereInputArgument[name];
      const offered = Object.entries(operators).filter(
        ([operator]) => inputs[type.name][operator],
      );

      for (const id of ids) {
        const [row] = (
          await run(`{ things(where: { id: { eq: ${id} } }) { ${name} } }`)
        ).things;

        for (const [operator, symbol] of offered) {
          compared++;
          const found = await run(
            `query ($v: ThingWhereInputArgument) {
              things(where: $v, orderBy: { id: asc }) { id }
            }`,
            { v: { [name]: { [operator]: row[name] } } },
          );

          const expected = await rowsOf(
            sql`select id::text from things where ${column} ${sql.raw(symbol)}
              (select ${column} from things where id = ${id}) order by things.id`,
          );

          if (!Bun.deepEquals(found.things, expected)) {
            wrong.push({ name, operator, value: row[name], found, expected });
          }
        }
      }
    }

    expect(wrong).toEqual([]);
    expect(compared).toBeGreaterThan(300);
  });
});

test(`random texts arrive as they were sent (seed ${SEED})`, async () => {
  const PIECES = [
    ..."abz09 _%\\'\"{}[](),:;$?*",
    "$1",
    "NULL",
    "null",
    "\n",
    "\t",
    "\r",
    "\u0001",
    "\u007f",
    "\u00a0",
    "\u2028",
    "ß",
    "e\u0301",
    "漢",
    "🦀",
    "👩‍👩‍👧",
    "\\u0041",
    "--",
    "/*",
  ];

  const { int, pick } = random();
  const text = () =>
    Array.from({ length: int(0, 8) }, () => pick(PIECES)).join("");

  const texts = pg.pgTable("texts", {
    id: pg.integer().primaryKey(),
    one: pg.text(),
    many: pg.text().array(),
    json: pg.jsonb(),
  });

  const db = await makeDBForTest(
    "create table texts (id integer primary key, one text, many text[], json jsonb)",
    defineRelations({ texts }, () => ({})),
  );

  const r = await rumble({ db, defaultLimit: null });
  r.abilities.texts.allow(["read", "create"]);
  r.implementObject({ table: "texts" });
  r.implementQuery({ table: "texts" });
  const inResolver = insideResolver(r);

  const rows = Array.from({ length: 150 }, (_, id) => ({
    id,
    one: text(),
    many: Array.from({ length: int(0, 3) }, text),
    json: { [`k${text()}`]: [text(), { a: text() }] },
  }));

  await inResolver((guarded) => guarded.texts.insert(rows));
  expect(await db.select().from(texts).orderBy(texts.id)).toEqual(rows);

  const { data }: any = await r.execute(
    { query: "{ texts(orderBy: { id: asc }) { id one many json } }" },
    {},
  );

  expect(data.texts).toEqual(rows.map((row) => ({ ...row, id: `${row.id}` })));

  for (const { id, one, many } of rows) {
    const found: any = await r.execute(
      {
        query: `query ($one: String, $many: [String!]) {
          same: texts(where: { one: { eq: $one }, many: { eq: $many } }) { id }
          within: texts(where: { many: { arrayContains: $many } }) { id }
        }`,
        variables: { one, many },
      },
      {},
    );

    const ids = (matches: (row: (typeof rows)[number]) => boolean) =>
      rows.filter(matches).map((row) => `${row.id}`);

    const answer = Object.fromEntries(
      Object.entries<any>(found.data ?? {}).map(([field, answers]) => [
        field,
        answers.map((row: any) => row.id).sort(),
      ]),
    );

    expect<unknown>({ id, one, many, ...answer }).toEqual({
      id,
      one,
      many,
      same: ids(
        (row) => row.one === one && Bun.deepEquals(row.many, many),
      ).sort(),
      within: ids((row) =>
        many.every((item) => row.many.includes(item)),
      ).sort(),
    });
  }
});

test("a table with 200 columns", async () => {
  const names = Array.from({ length: 200 }, (_, i) => `c${i}`);
  const types: any[] = [pg.text, pg.integer, pg.jsonb, pg.timestamp];
  const ddl = ["text", "integer", "jsonb", "timestamp"];
  const value = (i: number) =>
    [`t'${i}"`, i, { b: [i], a: null }, new Date(i)][i % 4];

  const wide: any = pg.pgTable("wide", {
    id: pg.integer().primaryKey(),
    parentId: pg.integer(),
    ...Object.fromEntries(names.map((name, i) => [name, types[i % 4]!()])),
  });

  const db = await makeDBForTest(
    `create table wide (id integer primary key, "parentId" integer,
       ${names.map((name, i) => `${name} ${ddl[i % 4]}`).join(", ")})`,
    defineRelations({ wide }, (r: any) => ({
      wide: {
        parent: r.one.wide({ from: r.wide.parentId, to: r.wide.id }),
      },
    })) as any,
  );

  const row = Object.fromEntries(names.map((name, i) => [name, value(i)]));
  await db.insert(wide).values([
    { id: 1, ...row },
    { id: 2, parentId: 1 },
  ]);

  const r: any = await rumble({ db });
  r.abilities.wide.allow("read");
  r.implementObject({ table: "wide" });
  r.implementQuery({ table: "wide", listName: "wides" });

  const fields = `id ${names.join(" ")}`;
  const { data, errors } = await r.execute(
    {
      query: `{ wides(orderBy: { id: asc }) { ${fields} parent { ${fields} } } }`,
    },
    {},
  );

  const full = { id: "1", ...JSON.parse(JSON.stringify(row)) };
  const empty = Object.fromEntries(names.map((name) => [name, null]));
  expect(errors).toBeUndefined();
  expect(data.wides).toEqual([
    { ...full, parent: null },
    { id: "2", ...empty, parent: full },
  ]);
});

describe("time zones of the process and of the database session", async () => {
  const { offset, drizzle, guarded, api } = await isolated("timeZones", [], {
    env: { TZ: "Europe/Berlin" },
  });

  test("don't move a date", () => {
    // else the process has no time zone, and this shows nothing
    expect(offset).toBe(-60);

    const night = "2024-03-31T02:30:00.000Z";
    const day = "2024-03-31T00:00:00.000Z";
    const row = { at: night, atZone: night, day, days: [day] };
    const rows = [
      { id: 1, ...row },
      { id: 2, ...row },
    ];

    expect(drizzle).toEqual(rows);
    expect(guarded).toEqual(rows);

    const answer = { ...row, day: "2024-03-31", days: ["2024-03-31"] };
    expect(api).toEqual({
      data: {
        times: [
          { id: "1", ...answer },
          { id: "2", ...answer },
        ],
      },
    });
  });
});

describe("numbers", async () => {
  const numbers = pg.pgTable("numbers", {
    id: pg.integer().primaryKey(),
    double: pg.doublePrecision(),
    real: pg.real(),
    big: pg.bigint({ mode: "bigint" }),
    numeric: pg.numeric(),
    required: pg.doublePrecision().notNull().default(0),
    list: pg.integer().array(),
  });

  const db = await makeDBForTest(
    `create table numbers (id integer primary key, double double precision,
       real real, big bigint, numeric numeric,
       required double precision not null default 0, list integer[]);
     insert into numbers (id, double) values (1, 123456789.12345679), (2, 0.25);
     insert into numbers (id, real) values (3, 36777448), (4, 0.25);
     insert into numbers (id, big) values
       (5, 9007199254740991), (6, 9007199254740993);
     insert into numbers (id, numeric) values (7, 1.5), (8, 'NaN'), (9, 'Infinity');
     insert into numbers (id, required) values (10, 1.5), (11, 'Infinity');
     insert into numbers (id, list) values (12, '{1,2}'), (13, '{1,null}');`,
    defineRelations({ numbers }, () => ({})),
  );

  const r = await rumble({ db, rest: true });
  r.abilities.numbers.allow("read");
  r.implementObject({ table: "numbers" });
  r.implementQuery({ table: "numbers" });
  r.queryField("echo", {
    type: "Float",
    args: { x: "Float" },
    resolve: ({ args }) => args.x,
  });

  const inResolver = insideResolver(r);
  const run = (query: string, variables?: Record<string, unknown>) =>
    r.execute({ query, variables }, {}) as Promise<any>;

  /**
   * The value of `column` in row `id`, and the rows that value finds.
   */
  const lookup = async (column: string, id: number) => {
    const [row] = (
      await run(`{ numbers(where: { id: { eq: ${id} } }) { ${column} } }`)
    ).data.numbers;

    const { data } = await run(
      `query ($where: NumberWhereInputArgument) { numbers(where: $where) { id } }`,
      { where: { [column]: { eq: row[column] } } },
    );

    return { value: row[column], finds: data.numbers };
  };

  /**
   * Whether the answer for `column` in row `id` fits the SDL.
   */
  const checked = async (column: string, id: number) => {
    const query = `{ numbers(where: { id: { eq: ${id} } }) { ${column} } }`;
    const { data, errors } = await run(query);

    // an error says that there is no such value, which is fine
    return errors
      ? []
      : (answeredByGraphqlJs(r.sdl(), query, data).errors ?? []);
  };

  test("small ones read back and find their row", async () => {
    expect(await lookup("double", 2)).toEqual({
      value: 0.25,
      finds: [{ id: "2" }],
    });

    expect(await lookup("big", 5)).toEqual({
      value: 9007199254740991,
      finds: [{ id: "5" }],
    });

    expect((await run("{ echo(x: 0.25) }")).data).toEqual({ echo: 0.25 });
  });

  // A JSON parser that takes shortcuts misses it for every eighth number.
  test("a double keeps its last digit", async () => {
    expect(await lookup("double", 1)).toEqual({
      value: 123456789.12345679,
      finds: [{ id: "1" }],
    });
  });

  test("a Float argument keeps its last digit", async () => {
    const query = "query ($x: Float!) { echo(x: $x) }";
    expect(await run(query, { x: 994822946.4552711 })).toEqual({
      data: { echo: 994822946.4552711 },
    });
  });

  // As a JSON number, JavaScript would round it.
  test("a bigint of the API finds its row", async () => {
    expect(await lookup("big", 6)).toEqual({
      value: "9007199254740993",
      finds: [{ id: "6" }],
    });
  });

  // 36777450 is shorter and the same `real`, but not what Postgres writes.
  test("a large real is the number Drizzle reads", async () => {
    const reals = (rows: any[]) => rows.map((row) => row.real);
    const where = { real: { isNotNull: true } } as const;
    const orderBy = { id: "asc" } as const;
    const drizzle: any = await db.query.numbers.findMany({ where, orderBy });
    expect(reals(drizzle)).toEqual([36777448, 0.25]);

    const rows: any = await inResolver((guarded) =>
      guarded.numbers.findMany({ where }),
    );

    rows.sort((a: any, b: any) => a.id - b.id);
    expect(reals(rows)).toEqual([36777448, 0.25]);
  });

  test("finite numbers and full lists fit the schema", async () => {
    expect(await checked("numeric", 7)).toEqual([]);
    expect(await checked("required", 10)).toEqual([]);
    expect(await checked("list", 12)).toEqual([]);
  });

  test("numerics that are no finite numbers fit the schema", async () => {
    expect([
      ...(await checked("numeric", 8)),
      ...(await checked("numeric", 9)),
    ]).toEqual([]);
  });

  test("a required column is never null without an error", async () => {
    expect(await checked("required", 11)).toEqual([]);
  });

  test("a list with a null item reaches resolvers, and fits the schema", async () => {
    const rows: any = await inResolver((guarded) =>
      guarded.numbers.findMany({ where: { id: 13 } }),
    );

    expect(rows[0].list).toEqual([1, null]);
    expect(await checked("list", 13)).toEqual([]);
  });

  test("a REST list keeps its other rows when a value has no form", async () => {
    const response = await r.handle(
      new Request("http://localhost/api/numbers"),
    );

    expect(response.status).toBe(200);
    expect(await response.json()).toHaveLength(13);
  });

  test("a value that GraphQL has no form for says so", async () => {
    const messages = async (column: string, id: number) => {
      const query = `{ numbers(where: { id: { eq: ${id} } }) { ${column} } }`;
      const { data, errors } = await run(query);
      return [data?.numbers, errors.map((error: any) => error.message)];
    };

    expect(await messages("numeric", 8)).toEqual([
      [{ numeric: null }],
      ["GraphQL has no number for NaN"],
    ]);

    expect(await messages("list", 13)).toEqual([
      [{ list: null }],
      ["an item of `list` is null"],
    ]);
  });
});

test("a value that doesn't fit its column is named in the log only", async () => {
  const people = pg.pgTable("people", {
    id: pg.integer().primaryKey(),
    // the table has a `bigint`
    taxNumber: pg.integer(),
  });

  const db = await makeDBForTest(
    `create table people (id integer primary key, "taxNumber" bigint);
     insert into people values (1, 12345678901);`,
    defineRelations({ people }, () => ({})),
  );

  const r: any = await rumble({ db, onError: () => {} });
  r.abilities.people.allow("read").when({ columns: ["id"] });
  r.implementObject({ table: "people" });
  r.implementQuery({ table: "people" });
  r.queryField("count", {
    type: "Int",
    resolve: async ({ guarded }: any) =>
      (await guarded.people.findMany()).length,
  });

  const { errors } = await r.execute({ query: "{ count }" }, {});
  expect(errors).toMatchObject([{ message: "Unexpected error." }]);
});
