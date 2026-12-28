// Random guarded writes by callers with different rights, made on the database
// and on a model of it in memory. After each write both hold the same rows, the
// caller got what the model says, and other instances heard of what changed.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import {
  callers,
  listener,
  outcomeOf,
  withoutTransactions,
} from "./guardedWrites";
import { type Random, random, SEED } from "./random";

const projects = pg.pgTable("projects", {
  id: pg.integer().primaryKey(),
  name: pg.text().notNull(),
});

const members = pg.pgTable(
  "members",
  {
    projectId: pg.integer().notNull(),
    name: pg.text().notNull(),
    role: pg.text().notNull(),
  },
  (t) => [pg.primaryKey({ columns: [t.projectId, t.name] })],
);

const tasks = pg.pgTable("tasks", {
  id: pg.integer().primaryKey(),
  projectId: pg.integer(),
  owner: pg.text().notNull(),
  title: pg.text().unique(),
  points: pg.integer(),
  open: pg.boolean().notNull(),
});

const TABLES = { projects, members, tasks };
type Table = keyof typeof TABLES;

const relations = defineRelations(TABLES, (r) => ({
  projects: {
    members: r.many.members({ from: r.projects.id, to: r.members.projectId }),
  },
  members: {
    project: r.one.projects({
      from: r.members.projectId,
      to: r.projects.id,
      optional: false,
    }),
  },
  tasks: {
    project: r.one.projects({ from: r.tasks.projectId, to: r.projects.id }),
  },
}));

const DDL = `
  create table projects (id int primary key, name text not null);
  create table members ("projectId" int not null references projects on delete cascade,
    name text not null, role text not null, primary key ("projectId", name));
  create table tasks (id int primary key, "projectId" int references projects on delete set null,
    owner text not null, title text unique, points int, open boolean not null);
`;

// the model

type Row = Record<string, any>;
type State = Record<Table, Row[]>;

const KEYS: Record<Table, string[]> = {
  projects: ["id"],
  members: ["projectId", "name"],
  tasks: ["id"],
};

/**
 * The state every round starts from.
 */
const START: State = {
  projects: [
    { id: 1, name: "one" },
    { id: 2, name: "two" },
    { id: 3, name: "three" },
  ],
  members: [
    { projectId: 1, name: "ada", role: "lead" },
    { projectId: 1, name: "bob", role: "dev" },
    { projectId: 2, name: "ada", role: "dev" },
    { projectId: 2, name: "bob", role: "lead" },
    { projectId: 2, name: "cleo", role: "lead" },
    { projectId: 3, name: "cleo", role: "dev" },
  ],
  tasks: [
    [1, 1, "ada", "a", 1, true],
    [2, 1, "ada", "b", 5, false],
    [3, 1, "bob", null, null, true],
    [4, 2, "bob", "c", 3, false],
    [5, 2, "ada", "d", 8, true],
    [6, 2, "cleo", null, 2, true],
    [7, 3, "cleo", "e", null, false],
    [8, null, "bob", "f", 4, true],
    [9, null, "ada", null, 6, false],
  ].map(([id, projectId, owner, title, points, open]) => {
    return { id, projectId, owner, title, points, open };
  }),
};

/**
 * A condition: for the database, and what it means for a row of the model.
 */
type Condition = {
  where: object;
  holds: (row: Row, state: State) => boolean;
};

/**
 * What one rule grants. Without `columns` it grants all of them.
 */
type Grant = Condition & { columns?: string[] };

const isMember = (state: State, projectId: number, me: string, role?: string) =>
  state.members.some(
    (m) =>
      m.projectId === projectId &&
      m.name === me &&
      (role === undefined || m.role === role),
  );

const inLedProject = (me: string): Condition => ({
  where: { project: { members: { name: me, role: "lead" } } },
  holds: (row, state) => isMember(state, row.projectId, me, "lead"),
});

const own = (me: string): Condition => ({
  where: { owner: me },
  holds: (row) => row.owner === me,
});

const everything: Condition = { where: {}, holds: () => true };

const WRITES = ["create", "update", "delete"] as const;
type Action = "read" | (typeof WRITES)[number];

/**
 * The rules of the callers but `root`, who may do everything, and `guest`, who
 * may only read.
 */
const RULES: Record<Table, Record<Action, (me: string) => Grant[]>> = {
  projects: {
    read: () => [everything],
    create: () => [],
    update: () => [],
    delete: (me) => [
      {
        where: { members: { name: me, role: "lead" } },
        holds: (row, state) => isMember(state, row.id, me, "lead"),
      },
    ],
  },
  members: {
    read: () => [everything],
    // a new lead can't be what makes the rule hold
    create: (me) => [
      {
        where: { ...inLedProject(me).where, role: "dev" },
        holds: (row, state) =>
          row.role === "dev" && inLedProject(me).holds(row, state),
      },
    ],
    update: (me) => [inLedProject(me)],
    delete: (me) => [inLedProject(me)],
  },
  tasks: {
    // open tasks without their points, those of your projects as a whole
    read: (me) => [
      {
        where: { open: true },
        holds: (row) => row.open,
        columns: ["id", "projectId", "owner", "title", "open"],
      },
      {
        where: { project: { members: { name: me } } },
        holds: (row, state) => isMember(state, row.projectId, me),
      },
    ],
    create: (me) => [
      { ...own(me), columns: ["id", "projectId", "owner", "title", "open"] },
    ],
    update: (me) => [
      { ...own(me), columns: ["projectId", "owner", "title", "open"] },
      { ...inLedProject(me), columns: ["owner", "points", "open"] },
    ],
    delete: (me) => [
      {
        where: { owner: me, open: false },
        holds: (row) => row.owner === me && !row.open,
      },
      inLedProject(me),
    ],
  },
};

const MOST_RULES = 2;

function grantsOf(me: string, table: Table, action: Action): Grant[] {
  if (me === "root") {
    return [everything];
  }

  return me === "guest" && action !== "read" ? [] : RULES[table][action](me);
}

/**
 * The application filter on reads: `cleo` doesn't see tasks with these titles.
 */
const hiddenFrom = (me: string, task: Row) =>
  me === "cleo" && ["a", "c"].includes(task.title);

const holding = (grants: Grant[], row: Row, state: State) =>
  grants.filter((g) => g.holds(row, state));

const exposes = (grants: Grant[], column: string) =>
  grants.some((g) => !g.columns || g.columns.includes(column));

/**
 * `rows` as `me` may read them.
 */
function readable(me: string, table: Table, rows: Row[], state: State): Row[] {
  const grants = grantsOf(me, table, "read");
  return rows
    .filter((row) => holding(grants, row, state).length > 0)
    .filter((row) => table !== "tasks" || !hiddenFrom(me, row))
    .map((row) => {
      const mine = holding(grants, row, state);
      const shown = Object.entries(row).filter(([name]) => exposes(mine, name));
      return Object.fromEntries(shown);
    });
}

/**
 * Whether Postgres would refuse `state`.
 */
function violates(state: State) {
  const exists = (id: number) => state.projects.some((p) => p.id === id);
  const titles = state.tasks.map((t) => t.title).filter((t) => t !== null);
  const keys = (table: Table) =>
    state[table].map((row) => KEYS[table].map((k) => row[k]).join());

  return (
    Object.keys(TABLES).some((table) => repeats(keys(table as Table))) ||
    repeats(titles) ||
    !state.members.every((m) => exists(m.projectId)) ||
    !state.tasks.every((t) => t.projectId === null || exists(t.projectId))
  );
}

const repeats = (values: unknown[]) => new Set(values).size < values.length;

/**
 * `state` without `gone`, and what the foreign keys make of that.
 */
function without(state: State, table: Table, gone: Row[]): State {
  const next = {
    ...state,
    [table]: state[table].filter((row) => !gone.includes(row)),
  };

  if (table === "projects") {
    const ids = gone.map((p) => p.id);
    next.members = next.members.filter((m) => !ids.includes(m.projectId));
    next.tasks = next.tasks.map((t) =>
      ids.includes(t.projectId) ? { ...t, projectId: null } : t,
    );
  }

  return next;
}

type Write = { table: Table } & (
  | { call: "insert"; rows: Row | Row[] }
  | { call: Update; condition: Condition; set: Row }
  | { call: Delete; condition: Condition }
);

const UPDATES = ["update", "updateOne", "updateOrThrow"] as const;
const DELETES = ["delete", "deleteOne", "deleteOrThrow"] as const;
type Update = (typeof UPDATES)[number];
type Delete = (typeof DELETES)[number];

/**
 * What a write leads to. Without `error`, `rows` are those the caller gets.
 */
type Effect = {
  state: State;
  rows?: Row[];
  error?: string;
  changed?: { kind: "insert" | "update" | "delete"; rows: Row[] };
};

/**
 * The error of a statement Postgres refuses.
 */
const BY_DATABASE = "database";

function effectOf(state: State, me: string, write: Write): Effect {
  const refuse = (error: string): Effect => ({ state, error });
  const { table } = write;

  if (write.call === "insert") {
    const rows = [write.rows].flat() as Row[];
    const grants = grantsOf(me, table, "create");
    const columns = rows.flatMap((row) => Object.keys(row));
    if (!columns.every((c) => exposes(grants, c))) {
      return refuse("FORBIDDEN");
    }

    const empty = Object.fromEntries(
      Object.keys(START[table][0]!).map((c) => [c, null]),
    );

    const added = rows.map((row) => ({ ...empty, ...row }));
    const next = { ...state, [table]: [...state[table], ...added] };
    if (violates(next)) {
      return refuse(BY_DATABASE);
    }

    if (added.some((row) => holding(grants, row, next).length === 0)) {
      return refuse("FORBIDDEN");
    }

    return {
      state: next,
      rows: readable(me, table, added, next),
      changed: { kind: "insert", rows: added },
    };
  }

  const isUpdate = "set" in write;
  const grants = grantsOf(me, table, isUpdate ? "update" : "delete");
  const columns = isUpdate ? Object.keys(write.set) : [];
  if (grants.length > 0 && !columns.every((c) => exposes(grants, c))) {
    return refuse("FORBIDDEN");
  }

  const found = state[table].filter(
    (row) =>
      write.condition.holds(row, state) &&
      holding(grants, row, state).length > 0,
  );

  const one = write.call === "updateOne" || write.call === "deleteOne";
  if (found.length === 0) {
    const fails = write.call !== "update" && write.call !== "delete";
    return fails ? refuse("NOT_FOUND") : { state, rows: [] };
  }

  if (one && found.length > 1) {
    return refuse("BAD_REQUEST");
  }

  if (!isUpdate) {
    const rows = readable(me, table, found, state);
    if (one && rows.length === 0) {
      return refuse("NOT_FOUND");
    }

    const changed = { kind: "delete" as const, rows: found };
    return { state: without(state, table, found), rows, changed };
  }

  for (const row of found) {
    const mine = holding(grants, row, state);
    if (!columns.every((c) => exposes(mine, c))) {
      return refuse("FORBIDDEN");
    }
  }

  const updated = new Map(found.map((row) => [row, { ...row, ...write.set }]));
  const next = {
    ...state,
    [table]: state[table].map((row) => updated.get(row) ?? row),
  };

  if (violates(next)) {
    return refuse(BY_DATABASE);
  }

  const after = [...updated.values()];
  if (after.some((row) => holding(grants, row, next).length === 0)) {
    return refuse("FORBIDDEN");
  }

  const rows = readable(me, table, after, next);
  if (one && rows.length === 0) {
    return refuse("NOT_FOUND");
  }

  return { state: next, rows, changed: { kind: "update", rows: after } };
}

// the writes

const PEOPLE = ["ada", "bob", "cleo"];
const CALLERS = ["ada", "ada", "bob", "bob", "cleo", "root", "guest"];
const TITLES = ["a", "b", "c", "d", "e", "f", "g", "h", null];

/**
 * A condition on `table`, which mostly names rows of `state`.
 */
function randomCondition(r: Random, table: Table, state: State): Condition {
  const known = (column: string, other: unknown) =>
    state[table].length > 0 && r.chance(0.85)
      ? r.pick(state[table])[column]
      : other;

  const equals = (column: string, value: unknown): Condition => ({
    where: { [column]: value },
    holds: (row) => row[column] === value,
  });

  if (table === "projects") {
    return equals("id", known("id", 4));
  }

  if (table === "members") {
    const project = equals("projectId", known("projectId", 4));
    const name = equals("name", known("name", "dan"));
    return r.pick([
      project,
      equals("role", "dev"),
      ...Array(4).fill(both(project, name)),
    ]);
  }

  const id = equals("id", known("id", 99));
  const points = r.int(1, 6);
  const name = r.pick(["one", "two", "three"]);
  const ids = [known("id", 99), known("id", 99), known("id", 99)];

  return r.pick<Condition>([
    id,
    id,
    id,
    { where: { id: { in: ids } }, holds: (row) => ids.includes(row.id) },
    equals("owner", r.pick(PEOPLE)),
    both(equals("owner", r.pick(PEOPLE)), equals("open", r.chance(0.5))),
    {
      where: { points: { gte: points } },
      holds: (row) => row.points !== null && row.points >= points,
    },
    {
      where: { project: { name } },
      holds: (row, state) =>
        state.projects.find((p) => p.id === row.projectId)?.name === name,
    },
    { where: { title: { isNull: true } }, holds: (row) => row.title === null },
    {
      where: { OR: [{ owner: "ada" }, { projectId: 2 }] },
      holds: (row) => row.owner === "ada" || row.projectId === 2,
    },
  ]);
}

const both = (a: Condition, b: Condition): Condition => ({
  where: { ...a.where, ...b.where },
  holds: (row, state) => a.holds(row, state) && b.holds(row, state),
});

function randomTask(r: Random, me: string): Row {
  return {
    id: r.int(1, 30),
    owner: r.chance(0.8) && PEOPLE.includes(me) ? me : r.pick(PEOPLE),
    open: r.chance(0.6),
    ...(r.chance(0.6) && { projectId: r.pick([1, 2, 3, 3, 4, null]) }),
    ...(r.chance(0.5) && { title: r.pick(TITLES) }),
    ...(r.chance(0.1) && { points: r.int(1, 9) }),
  };
}

function randomSet(r: Random): Row {
  const set = {
    ...(r.chance(0.35) && { title: r.pick(TITLES) }),
    ...(r.chance(0.35) && { points: r.pick([null, r.int(1, 9)]) }),
    ...(r.chance(0.35) && { open: r.chance(0.5) }),
    ...(r.chance(0.2) && { owner: r.pick(PEOPLE) }),
    ...(r.chance(0.2) && { projectId: r.pick([1, 2, 3, 4, null]) }),
  };

  return Object.keys(set).length > 0 ? set : { open: false };
}

function randomWrite(r: Random, me: string, state: State): Write {
  const table = r.pick<Table>(["tasks", "tasks", "tasks", "members"]);
  const kind = r.pick(["insert", "update", "update", "delete"]);

  if (r.chance(0.08)) {
    return kind === "insert"
      ? {
          table: "projects",
          call: "insert",
          rows: { id: r.int(1, 4), name: "new" },
        }
      : {
          table: "projects",
          call: r.pick(DELETES),
          condition: randomCondition(r, "projects", state),
        };
  }

  if (kind === "insert") {
    const row = () =>
      table === "tasks"
        ? randomTask(r, me)
        : {
            projectId: r.int(1, 3),
            name: r.pick([...PEOPLE, "dan", "eve"]),
            role: r.pick(["dev", "dev", "lead"]),
          };

    const rows = r.chance(0.6) ? row() : [row(), row()].slice(r.int(0, 1));
    return { table, call: "insert", rows };
  }

  const condition = randomCondition(r, table, state);
  if (kind === "delete") {
    return { table, call: r.pick(DELETES), condition };
  }

  const set =
    table === "tasks" ? randomSet(r) : { role: r.pick(["dev", "lead"]) };

  return { table, call: r.pick(UPDATES), condition, set };
}

/**
 * Whether `updateOrThrow` or `deleteOrThrow` writes rows the caller can't read.
 * What they answer then is the subject of the last tests.
 */
const throwsUnseen = ({ rows, changed }: Effect, { call }: Write) =>
  call.endsWith("OrThrow") && changed !== undefined && rows?.length === 0;

// the database

async function setup(transactions = true) {
  const db = await makeDBForTest(DDL, relations);
  const { pubsub, announced } = listener();
  const r: any = await rumble({
    db: transactions ? db : withoutTransactions(db),
    pubsub,
  });

  for (const table of Object.keys(TABLES) as Table[]) {
    for (const action of ["read", ...WRITES] as const) {
      for (let i = 0; i < MOST_RULES; i++) {
        r.abilities[table].allow(action).when(({ context: { me } }: any) => {
          const { where, columns } = grantsOf(me, table, action)[i] ?? {};
          return where && { where, columns };
        });
      }
    }

    r.implementObject({ table });
    r.implementQuery({ table });
  }

  r.abilities.tasks
    .filter("read")
    .by(({ entities, context: { me } }: any) =>
      entities.filter((task: Row) => !hiddenFrom(me, task)),
    );

  const reset = async () => {
    await db.$client.query("truncate projects, members, tasks");

    for (const [name, rows] of Object.entries(START)) {
      await db.insert(TABLES[name as Table]).values(rows as any);
    }
  };

  return {
    as: callers<{ me: string }>(r),
    db,
    reset,

    /**
     * The changes since the last call: `tasks;update;["1"]`, with their keys
     * in order.
     */
    announced: () => announced().map(sortedKeys),
  };
}

/**
 * All rows, read by Drizzle, in the order of their keys.
 */
async function stored(db: any): Promise<State> {
  return {
    projects: await db.select().from(projects).orderBy(projects.id),
    members: await db
      .select()
      .from(members)
      .orderBy(members.projectId, members.name),
    tasks: await db.select().from(tasks).orderBy(tasks.id),
  };
}

const byKey = (table: Table) => (a: Row, b: Row) => {
  for (const key of KEYS[table]) {
    if (a[key] !== b[key]) {
      return a[key] < b[key] ? -1 : 1;
    }
  }

  return 0;
};

const inOrder = (state: State): State => ({
  projects: state.projects.toSorted(byKey("projects")),
  members: state.members.toSorted(byKey("members")),
  tasks: state.tasks.toSorted(byKey("tasks")),
});

/**
 * Makes the write through `guarded`: the rows the caller gets, or the error.
 */
async function make(guarded: any, write: Write) {
  const { table, call } = write;
  const outcome = await outcomeOf<Row | Row[] | undefined>(
    write.call === "insert"
      ? guarded[table].insert(write.rows)
      : guarded[table][call]({
          where: write.condition.where,
          ...("set" in write && { set: write.set }),
        }),
  );

  if (!("value" in outcome)) {
    const byDatabase = /violates (unique|foreign key) constraint/;
    return {
      error: byDatabase.test(outcome.message)
        ? BY_DATABASE
        : (outcome.code ?? outcome.message),
    };
  }

  const rows = [outcome.value ?? []].flat() as Row[];
  return { rows: rows.toSorted(byKey(table)) };
}

/**
 * What the model says `make` answers.
 */
const answerOf = ({ rows, error }: Effect, { table }: Write) =>
  error === undefined
    ? { rows: (rows ?? []).toSorted(byKey(table)) }
    : { error };

/**
 * What is announced of a write.
 */
function announcementOf({ changed }: Effect, { table }: Write): string[] {
  if (!changed) {
    return [];
  }

  const keys = changed.rows.map((row) => {
    const values = KEYS[table].map((k) => String(row[k]));
    return values.length > 1 ? JSON.stringify(values) : values[0]!;
  });

  // rows a foreign key changes along are not known one by one
  const along =
    table === "projects" && changed.kind === "delete"
      ? ["members", "tasks"]
      : [];

  return [
    `${table};${changed.kind};${JSON.stringify(keys.toSorted())}`,
    ...along,
  ];
}

/**
 * Counts the outcomes, to check that the random writes were worth making.
 */
function tallied() {
  const counts: Record<string, number> = {};
  const add = ({ error, changed }: Effect) => {
    const outcome = error ?? (changed ? "changed" : "nothing");
    counts[outcome] = (counts[outcome] ?? 0) + 1;
  };

  const rare = (atLeast: number) =>
    ["changed", "nothing", "NOT_FOUND", "FORBIDDEN", "BAD_REQUEST", BY_DATABASE]
      .filter((outcome) => (counts[outcome] ?? 0) < atLeast)
      .map((outcome) => `${outcome}: ${counts[outcome] ?? 0}`);

  return { add, rare };
}

/**
 * The write as a failing test shows it.
 */
const describeWrite = (me: string, write: Write) =>
  JSON.stringify({ me, ...write });

describe.each([
  ["in transactions", true],
  ["undone by hand, on a driver without transactions", false],
] as const)("guarded writes %s", (_name, transactions) => {
  test("do what the caller's rules say, or nothing", async () => {
    const { as, db, reset, announced } = await setup(transactions);
    const r = random();
    const tally = tallied();

    for (let round = 0; round < 6; round++) {
      await reset();
      let state = inOrder(START);

      for (let step = 0; step < 40; step++) {
        const me = r.pick(CALLERS);
        const write = randomWrite(r, me, state);
        const effect = effectOf(state, me, write);
        if (throwsUnseen(effect, write)) {
          continue;
        }

        const answer = await as({ me }, ({ guarded }) => make(guarded, write));
        const told = {
          seed: SEED,
          round,
          step,
          write: describeWrite(me, write),
        };
        state = inOrder(effect.state);
        expect({
          ...told,
          answer,
          stored: await stored(db),
          announced: announced(),
        }).toEqual({
          ...told,
          answer: answerOf(effect, write),
          stored: state,
          announced: announcementOf(effect, write),
        });

        tally.add(effect);
      }
    }

    expect(tally.rare(5)).toEqual([]);
  }, 20_000);
});

test("transactions keep what they committed, however they nest and fail", async () => {
  const { as, db, reset, announced } = await setup();
  const r = random();
  const undo = new Error("undo");
  const tally = tallied();
  let committed = 0;
  let undone = 0;
  let state = inOrder(START);
  await reset();

  for (let round = 0; round < 40; round++) {
    const me = r.pick(CALLERS);
    const log: string[] = [];

    /**
     * Makes random writes with `tools`, some in transactions of their own, and
     * fails at the end or resolves to the state they lead to.
     */
    const steps = async (
      tools: any,
      from: State,
      depth: number,
    ): Promise<State> => {
      let now = from;
      for (let step = r.int(1, 4); step > 0; step--) {
        if (depth < 3 && r.chance(0.25)) {
          log.push("begin");

          const nested = await outcomeOf<State>(
            tools.transaction((t: any) => steps(t, now, depth + 1)),
          );

          log.push("value" in nested ? "commit" : "rollback");
          now = "value" in nested ? nested.value : now;
        } else if (r.chance(0.2)) {
          const points = r.int(10, 99);
          log.push(`own statement: points ${points}`);
          await tools.tx.update(tasks).set({ points });
          now = { ...now, tasks: now.tasks.map((t) => ({ ...t, points })) };
        } else {
          const write = randomWrite(r, me, now);
          const effect = effectOf(now, me, write);
          if (throwsUnseen(effect, write)) {
            continue;
          }

          log.push(describeWrite(me, write));
          expect({ log, answer: await make(tools.guarded, write) }).toEqual({
            log,
            answer: answerOf(effect, write),
          });

          tally.add(effect);
          now = inOrder(effect.state);
        }

        // the transaction sees its own writes
        expect({ log, stored: await stored(tools.tx) }).toEqual({
          log,
          stored: now,
        });
      }

      if (r.chance(0.35)) {
        throw undo;
      }

      return now;
    };

    const outcome = await outcomeOf<State>(
      as({ me }, ({ transaction }) =>
        transaction((t: any) => steps(t, state, 1)),
      ),
    );

    if ("value" in outcome) {
      committed++;
      state = outcome.value;
    } else {
      undone++;
      expect(outcome.message).toBe("undo");
      expect({ log, announced: announced() }).toEqual({ log, announced: [] });
    }

    announced();
    expect({ log, stored: await stored(db) }).toEqual({ log, stored: state });
  }

  expect(tally.rare(1)).toEqual([]);
  expect({ committed: committed > 5, undone: undone > 5 }).toEqual({
    committed: true,
    undone: true,
  });
}, 20_000);

/**
 * The keys of an announcement come in the order of the database.
 */
function sortedKeys(line: string) {
  const [table, kind, ...keys] = line.split(";");
  if (!kind) {
    return line;
  }

  const sorted = JSON.parse(keys.join(";")).toSorted();
  return `${table};${kind};${JSON.stringify(sorted)}`;
}
