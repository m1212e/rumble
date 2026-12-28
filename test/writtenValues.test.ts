// Guarded writes store what the same write through Drizzle stores, and refuse
// what it refuses: edge values of every column type, and columns left out.
import { beforeAll, describe, expect, test } from "bun:test";
import { defineRelations, eq, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { callers, outcomeOf, withoutTransactions } from "./guardedWrites";
import { isolated } from "./isolated";

const mood = pg.pgEnum("mood", ["sad", "ok"]);
const uid = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";

/**
 * By column: how it is declared, its SQL type, values it takes and values the
 * database refuses.
 */
const COLUMNS: Record<string, [any, string, unknown[], unknown[]]> = {
  small: [pg.smallint(), "smallint", [0, -32768, 32767, null], [32768]],
  int: [pg.integer(), "integer", [-0, 2 ** 31 - 1, null], [2 ** 31]],
  bigNumber: [pg.bigint({ mode: "number" }), "bigint", [2 ** 53, 1e18], [1e19]],
  big: [
    pg.bigint({ mode: "bigint" }),
    "bigint",
    [2n ** 62n + 1n, -(2n ** 63n), null],
    [2n ** 63n],
  ],
  bigText: [
    pg.bigint({ mode: "string" }),
    "bigint",
    ["9223372036854775807", "-9"],
    ["9223372036854775808", "1.5", "", "nine"],
  ],
  real: [pg.real(), "real", [0.1, -0, NaN, -Infinity, null], []],
  double: [
    pg.doublePrecision(),
    "double precision",
    [0.1 + 0.2, 1e308, 5e-324, -0, NaN, Infinity, null],
    [],
  ],
  price: [
    pg.numeric(),
    "numeric",
    [
      "1.50",
      "0001.10",
      "NaN",
      "Infinity",
      "1e400",
      "123456789.123456789",
      null,
    ],
    ["", "1,5"],
  ],
  priceNumber: [
    pg.numeric({ mode: "number" }),
    "numeric",
    [1.5, 1e21, 1e-7, 0.1 + 0.2, NaN, Infinity],
    [],
  ],
  flag: [pg.boolean(), "boolean", [true, false, null], []],
  text: [
    pg.text(),
    "text",
    ["", " ", "a'b\"c\\d$1;--", "ö\u{1F600}", "null", "NaN", null],
    ["a\u0000b"],
  ],
  short: [
    pg.varchar({ length: 5 }),
    "varchar(5)",
    ["", "abcde", "abcde  ", null],
    ["abcdef"],
  ],
  uid: [pg.uuid(), "uuid", [uid, uid.toUpperCase(), null], ["", "x"]],
  json: [
    pg.json(),
    "json",
    [
      ...[null, "text", "", "null", '{"a":1}', 5, 0, true, false, [], {}],
      ...[{ b: 1, a: undefined }, [undefined, null], { at: new Date(0) }],
      ...[{ n: NaN }, { deep: [1, { x: null }] }, "a\u0000"],
    ],
    [],
  ],
  jsonb: [
    pg.jsonb(),
    "jsonb",
    [
      ...[null, "text", "", "null", '{"a":1}', 5, 0, true, false, [], {}],
      ...[{ b: 1, a: undefined }, [undefined, null], { at: new Date(0) }],
      ...[{ n: NaN }, 0.1, 1.5e300],
    ],
    ["a\u0000"],
  ],
  at: [
    pg.timestamp(),
    "timestamp",
    [
      ...[new Date("2024-05-01T10:00:00.123Z"), new Date(0), new Date(-1)],
      ...[new Date("-000001-05-01T00:00:00Z"), new Date(8.64e15), null],
    ],
    [new Date(NaN)],
  ],
  atZone: [
    pg.timestamp({ withTimezone: true }),
    "timestamptz",
    [new Date("2024-05-01T10:00:00.123Z"), new Date(253402300800000), null],
    [new Date(NaN)],
  ],
  atText: [
    pg.timestamp({ mode: "string" }),
    "timestamp",
    ["2024-05-01 10:00:00.123456", "2024-05-01T10:00:00+05", "-infinity"],
    ["", "2024-13-01"],
  ],
  day: [
    pg.date(),
    "date",
    ["2024-05-01", "0044-03-15 BC", "infinity", null],
    ["2024-02-30", ""],
  ],
  dayDate: [
    pg.date({ mode: "date" }),
    "date",
    [new Date("2024-05-01T23:59:59.999Z"), new Date(0), null],
    [new Date(NaN)],
  ],
  bytes: [
    pg.bytea(),
    "bytea",
    [
      ...[Buffer.from([]), Buffer.from([0, 255]), Buffer.from("\\x01"), null],
      Buffer.from([1, 2, 3, 4]).subarray(1, 3),
    ],
    [],
  ],
  mood: [mood(), "mood", ["ok", null], ["OK", ""]],
  ints: [pg.integer().array(), "integer[]", [[], [1, -2], null], [[2 ** 31]]],
  texts: [
    pg.text().array(),
    "text[]",
    [
      ...[[], [""], [" "], ["null", "NULL"], null],
      ['a"b', "c,d", "{e}", "f\\g", "h'i"],
    ],
    [["a\u0000"]],
  ],
  doubles: [
    pg.doublePrecision().array(),
    "double precision[]",
    [[0.1, NaN, -Infinity]],
    [],
  ],
  prices: [pg.numeric().array(), "numeric[]", [["1.50", "NaN"]], [["x"]]],
  days: [
    pg.timestamp().array(),
    "timestamp[]",
    [[new Date(0), new Date(1)], []],
    [[new Date(NaN)]],
  ],
  flags: [pg.boolean().array(), "boolean[]", [[true, false]], []],
  docs: [
    pg.jsonb().array(),
    "jsonb[]",
    [[{ a: 1 }, "text", 1], [[1, 2]], []],
    [],
  ],
  moods: [mood().array(), "mood[]", [["ok", "sad"], []], [["nope"]]],
  uids: [pg.uuid().array(), "uuid[]", [[uid], []], [["x"]]],
};

const NAMES = Object.keys(COLUMNS);

const samples = (name: string) =>
  pg.pgTable(name, {
    id: pg.integer().primaryKey(),
    ...Object.fromEntries(NAMES.map((c) => [c, COLUMNS[c]![0]])),
  } as { id: any; [column: string]: any });

/**
 * Columns the database, Drizzle or both fill.
 */
function filled(name: string) {
  let made = 0;
  let changed = 0;
  return pg.pgTable(name, {
    id: pg.serial().primaryKey(),
    word: pg.text().default("word"),
    must: pg.text().notNull().default("must"),
    doc: pg.jsonb().default({ a: 1 }),
    tags: pg.text().array().default(["x"]),
    renamed: pg.integer("other_name").default(7),
    made: pg.text().$defaultFn(() => `made ${++made}`),
    changed: pg.integer().$onUpdate(() => ++changed),
    both: pg
      .text()
      .$defaultFn(() => "new")
      .$onUpdate(() => "changed"),
    doubled: pg.integer().generatedAlwaysAs(sql`char_length(must) * 2`),
  });
}

const guardedTables = { samples: samples("samples"), filled: filled("filled") };
const controls = {
  samples: samples("control_samples"),
  filled: filled("control_filled"),
};

const createTables = (prefix: string) => `
  create table ${prefix}samples (id integer primary key,
    ${NAMES.map((c) => `"${c}" ${COLUMNS[c]![1]}`).join(", ")});
  create table ${prefix}filled (id serial primary key, word text default 'word',
    must text not null default 'must', doc jsonb default '{"a": 1}',
    tags text[] default '{x}', other_name int default 7, made text, changed int,
    "both" text, doubled int generated always as (char_length(must) * 2) stored);
`;

let db: any;
let guard: <T>(body: (guarded: any) => Promise<T>) => Promise<T>;

beforeAll(async () => {
  db = await makeDBForTest(
    `create type mood as enum ('sad', 'ok');
     ${createTables("")} ${createTables("control_")}`,
    defineRelations(guardedTables, () => ({})),
  );

  const r: any = await rumble({ db });
  for (const table of Object.keys(guardedTables)) {
    r.abilities[table].allow(["read", "create", "update"]);
    r.implementObject({ table });
    r.implementQuery({ table });
  }

  const as = callers(r);
  guard = (body) => as({}, ({ guarded }) => body(guarded));
});

/**
 * Writes `value` to a column of a new row and returns the text the database has
 * for it then, or "refused".
 */
type Writer = (column: string, value: unknown) => Promise<string | null>;

let lastId = 0;

/**
 * Writes with `insert` or with `update`, after which it reads the text from the
 * table `name`.
 */
const writer =
  (
    name: string,
    write: (id: number, values: object) => Promise<unknown>,
  ): Writer =>
  async (column, value) => {
    const id = ++lastId;
    const written = await outcomeOf(write(id, { [column]: value }));
    if (!("value" in written)) {
      return "refused";
    }

    const { rows } = await db.execute(
      sql.raw(`select "${column}"::text as text from ${name} where id = ${id}`),
    );

    return rows[0].text;
  };

/**
 * An update of a row that has no values yet.
 */
const updating =
  (name: string, update: (id: number, set: object) => Promise<unknown>) =>
  async (id: number, set: object) => {
    await db.execute(sql.raw(`insert into ${name} (id) values (${id})`));
    await update(id, set);
  };

const WRITERS: Record<string, { guarded: Writer; drizzle: Writer }> = {
  insert: {
    guarded: writer("samples", (id, values) =>
      guard((guarded) => guarded.samples.insert({ id, ...values })),
    ),
    drizzle: writer("control_samples", (id, values) =>
      db.insert(controls.samples).values({ id, ...values }),
    ),
  },
  update: {
    guarded: writer(
      "samples",
      updating("samples", (id, set) =>
        guard((guarded) => guarded.samples.updateOne({ where: { id }, set })),
      ),
    ),
    drizzle: writer(
      "control_samples",
      updating("control_samples", (id, set) =>
        db.update(controls.samples).set(set).where(eq(controls.samples.id, id)),
      ),
    ),
  },
};

/**
 * What the database has after each of `values` was written by `write`.
 */
async function storedBy(write: Writer, column: string, values: unknown[]) {
  const stored = [];
  for (const value of values) {
    stored.push({ value, text: await write(column, value) });
  }

  return stored;
}

describe.each(Object.keys(WRITERS))("%s", (kind) => {
  const { guarded, drizzle } = WRITERS[kind]!;

  test.each(NAMES)("%s: stores what Drizzle stores", async (column) => {
    const [, , taken, refused] = COLUMNS[column]!;
    const control = await storedBy(drizzle, column, taken);
    expect(control.filter(({ text }) => text === "refused")).toEqual([]);

    expect(await storedBy(guarded, column, taken)).toEqual(control);
    expect(await storedBy(guarded, column, refused)).toEqual(
      refused.map((value) => ({ value, text: "refused" })),
    );
  });
});

const INSERTS: (object | object[])[] = [
  {},
  [{}, {}],
  { word: null, doc: null, tags: null, renamed: null, made: null },
  { word: undefined, must: undefined, doc: undefined, made: undefined },
  { word: "", must: "", tags: [], changed: 5, both: "mine" },
  // a list whose rows name different columns
  [{ word: "a" }, { must: "b", renamed: 1 }, { tags: ["q"], both: null }],
  [{ word: "a" }, { word: undefined }, { word: null }],
  [{ id: 1000 }, {}],
];

const SETS: object[] = [
  { word: "a" },
  { word: null, doc: null, tags: null, both: null },
  { word: "a", must: undefined, changed: undefined },
  { must: "longer", changed: 5, both: "mine" },
  { renamed: null, tags: [] },
];

test("columns a write leaves out are filled as Drizzle fills them", async () => {
  const all = async (table: any) => db.select().from(table).orderBy(table.id);

  for (const values of INSERTS) {
    await db.insert(controls.filled).values(values);
    await guard((guarded) => guarded.filled.insert(values));

    expect({ values, rows: await all(guardedTables.filled) }).toEqual({
      values,
      rows: await all(controls.filled),
    });
  }

  for (const set of SETS) {
    await db.update(controls.filled).set(set);
    await guard((guarded) =>
      guarded.filled.update({ where: { id: { gt: 0 } }, set }),
    );

    expect({ set, rows: await all(guardedTables.filled) }).toEqual({
      set,
      rows: await all(controls.filled),
    });
  }
});

// Today whole number columns cut the fraction off and take the others as null.
test.failing("numbers that are not whole are refused for whole number columns", async () => {
  const stored = [];
  for (const column of ["small", "int", "bigNumber"]) {
    for (const value of [19.99, -0.5, NaN, Infinity]) {
      const text = await WRITERS.insert!.guarded(column, value);
      stored.push({ column, value, text });
    }
  }

  expect(stored.filter(({ text }) => text !== "refused")).toEqual([]);
});

// Today it is stored as Infinity.
test.failing("a number too large for a `real` column is refused", async () => {
  expect(await WRITERS.insert!.guarded("real", 1e39)).toBe("refused");
});

// Today the database refuses arrays with null, and [null] is stored as null.
test.failing("arrays with null are written as they were read", async () => {
  await db.execute(
    sql`insert into samples (id, texts, ints) values (-1, '{a,NULL}', '{NULL}')`,
  );

  const { texts, ints } = await guard<any>((guarded) =>
    guarded.samples.findFirst({ where: { id: -1 } }),
  );

  const written = await outcomeOf(
    guard((guarded) => guarded.samples.insert({ id: -2, texts, ints })),
  );

  expect({ texts, ints, written }).toMatchObject({
    texts: ["a", null],
    ints: [null],
    written: { value: { texts: ["a", null], ints: [null] } },
  });
});

// Today the row can't be written back, so the refused update stays.
test.failing("a refused update of a row with null in an array is undone", async () => {
  const r: any = await rumble({ db: withoutTransactions(db) });
  r.abilities.samples.allow("read");
  r.abilities.samples.allow("update").when({ where: { flag: true } });
  r.implementObject({ table: "samples" });
  r.implementQuery({ table: "samples" });

  await db.execute(
    sql`insert into samples (id, flag, texts) values (-3, true, '{a,NULL}')`,
  );

  // the rule doesn't hold for the new row
  await outcomeOf(
    callers(r)({}, ({ guarded }) =>
      guarded.samples.updateOne({
        where: { id: -3 },
        set: { flag: false, texts: ["b"] },
      }),
    ),
  );

  const { rows } = await db.execute(
    sql`select flag, texts from samples where id = -3`,
  );

  expect(rows).toEqual([{ flag: true, texts: ["a", null] }]);
});

// Today it stops the engine, and each later request of the process fails.
test.failing("an update with nothing to set leaves the engine running", async () => {
  expect(await isolated("nothingToSet")).toEqual({
    value: { data: { jobs: [{ id: 1, note: "old" }] } },
  });
});
