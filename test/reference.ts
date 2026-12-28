// A small blog that graphql-js serves from the rows in memory, with plain
// resolvers over rumble's own schema: what rumble has to answer. Comes with
// random queries for it.
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { buildSchema, execute, parse, validate } from "graphql";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { type Random, random } from "./random";

// `rank` tells the rows of a table apart, for lists with one possible order.
// Reading a `blob` is what the planner can't do with one statement.
const users = pg.pgTable("users", {
  id: pg.text().primaryKey(),
  name: pg.text(),
  age: pg.integer(),
  active: pg.boolean(),
  rank: pg.integer().notNull(),
  blob: pg.bytea(),
});

const posts = pg.pgTable("posts", {
  id: pg.text().primaryKey(),
  title: pg.text(),
  score: pg.integer(),
  published: pg.boolean(),
  rank: pg.integer().notNull(),
  ownerId: pg.text("owner_id"),
  editorId: pg.text("editor_id"),
  blob: pg.bytea(),
});

const comments = pg.pgTable("comments", {
  id: pg.text().primaryKey(),
  text: pg.text(),
  likes: pg.integer(),
  draft: pg.boolean().notNull(),
  rank: pg.integer().notNull(),
  postId: pg.text("post_id"),
  authorId: pg.text("author_id"),
  blob: pg.bytea(),
});

const relations = defineRelations({ users, posts, comments }, (r) => ({
  users: {
    posts: r.many.posts({
      from: r.users.id,
      to: r.posts.ownerId,
      alias: "owner",
    }),
    edited: r.many.posts({
      from: r.users.id,
      to: r.posts.editorId,
      alias: "editor",
    }),
    comments: r.many.comments({ from: r.users.id, to: r.comments.authorId }),
  },
  posts: {
    owner: r.one.users({
      from: r.posts.ownerId,
      to: r.users.id,
      alias: "owner",
    }),
    editor: r.one.users({
      from: r.posts.editorId,
      to: r.users.id,
      alias: "editor",
    }),
    comments: r.many.comments({ from: r.posts.id, to: r.comments.postId }),
  },
  comments: {
    post: r.one.posts({ from: r.comments.postId, to: r.posts.id }),
    author: r.one.users({ from: r.comments.authorId, to: r.users.id }),
  },
}));

const DDL = `
  create table users (id text primary key, name text, age integer, active boolean,
    rank integer not null, blob bytea);
  create table posts (id text primary key, title text, score integer, published boolean,
    rank integer not null, owner_id text, editor_id text, blob bytea);
  create table comments (id text primary key, text text, likes integer, draft boolean not null,
    rank integer not null, post_id text, author_id text, blob bytea);
`;

export type Row = Record<string, any>;

type Relation = {
  target: TableName;
  many: boolean;
  from: string;
  to: string;
};

type Table = {
  type: string;
  single: string;
  columns: string[];

  /**
   * The columns random queries filter and sort by.
   */
  numbers: string[];
  flags: string[];
  relations: Record<string, Relation>;
};

type TableName = "users" | "posts" | "comments";

const many = (target: TableName, to: string): Relation => ({
  target,
  many: true,
  from: "id",
  to,
});

const one = (target: TableName, from: string): Relation => ({
  target,
  many: false,
  from,
  to: "id",
});

const TABLES: Record<TableName, Table> = {
  users: {
    type: "User",
    single: "user",
    columns: ["id", "name", "age", "active", "rank"],
    numbers: ["age"],
    flags: ["active"],
    relations: {
      posts: many("posts", "ownerId"),
      edited: many("posts", "editorId"),
      comments: many("comments", "authorId"),
    },
  },
  posts: {
    type: "Post",
    single: "post",
    columns: ["id", "title", "score", "published", "rank", "editorId"],
    numbers: ["score"],
    flags: ["published"],
    relations: {
      owner: one("users", "ownerId"),
      editor: one("users", "editorId"),
      comments: many("comments", "postId"),
    },
  },
  comments: {
    type: "Comment",
    single: "comment",
    columns: ["id", "text", "likes", "draft", "rank"],
    numbers: [],
    flags: ["draft"],
    relations: {
      post: one("posts", "postId"),
      author: one("users", "authorId"),
    },
  },
};

/**
 * What a caller sees of a table's rows, in JavaScript.
 */
type View = {
  /**
   * The rows the rules grant. Conditions on a relation ask for these.
   */
  granted?: (row: Row) => boolean;

  /**
   * The rows the application filter keeps of them.
   */
  kept?: (row: Row) => boolean;

  /**
   * The columns the caller sees of a row, with null for the others.
   */
  shown?: (row: Row) => Row;

  /**
   * The most rows a list has.
   */
  limit?: number;
};

export type Views = Partial<Record<TableName, View>>;

type Truth = boolean | null;

const every = (parts: Truth[]): Truth =>
  parts.includes(false) ? false : parts.includes(null) ? null : true;

const some = (parts: Truth[]): Truth =>
  parts.includes(true) ? true : parts.includes(null) ? null : false;

const not = (truth: Truth): Truth => (truth === null ? null : !truth);

/**
 * A condition on a column, null like in SQL when it compares a null.
 */
function compare(value: any, filter: Row): Truth {
  return every(
    Object.entries(filter).map(([op, operand]) => {
      if (op === "isNull") {
        return (value === null) === operand;
      }

      if (value === null) {
        return null;
      }

      switch (op) {
        case "eq":
          return value === operand;
        case "ne":
          return value !== operand;
        case "gt":
          return value > operand;
        case "lte":
          return value <= operand;
        case "in":
          return operand.includes(value);
        default:
          throw new Error(`the reference has no operator ${op}`);
      }
    }),
  );
}

/**
 * Postgres' order: nulls come last, and first when descending.
 */
function byKeys(orderBy: Row = {}) {
  const keys = Object.entries(orderBy);

  return (a: Row, b: Row) => {
    for (const [key, direction] of keys) {
      const [x, y] = direction === "asc" ? [a[key], b[key]] : [b[key], a[key]];
      if (x !== y) {
        return x === null ? 1 : y === null ? -1 : x < y ? -1 : 1;
      }
    }

    return 0;
  };
}

/**
 * Answers queries from `rows` with graphql-js.
 */
export function makeReference(
  sdl: string,
  rows: Record<TableName, Row[]>,
  views: Views = {},
  defaultLimit = Number.POSITIVE_INFINITY,
) {
  const schema = buildSchema(sdl);
  const names = Object.keys(TABLES) as TableName[];

  /**
   * How many lists showed some of their rows and left others out.
   */
  const stats = { partial: 0 };

  const relatedTo = (row: Row, { target, from, to }: Relation) =>
    rows[target].filter(
      (other) =>
        row[from] === other[to] && (views[target]?.granted?.(other) ?? true),
    );

  const matches = (table: TableName, row: Row, where: Row = {}): Truth =>
    every(
      Object.entries(where).map(([key, value]) => {
        const nested = (w: Row) => matches(table, row, w);
        const relation = TABLES[table].relations[key];
        if (relation) {
          return relatedTo(row, relation).some(
            (other) => matches(relation.target, other, value) === true,
          );
        }

        switch (key) {
          case "AND":
            return every(value.map(nested));
          case "OR":
            return some(value.map(nested));
          case "NOT":
            return not(nested(value));
          default:
            return compare(row[key], value);
        }
      }),
    );

  const list = (table: TableName, from: Row[], args: Row) => {
    const {
      granted,
      kept,
      limit: most = Number.POSITIVE_INFINITY,
    } = views[table] ?? {};

    const found = from
      .filter((row) => (granted?.(row) ?? true) && (kept?.(row) ?? true))
      .filter((row) => matches(table, row, args.where) === true)
      .sort(byKeys(args.orderBy));

    const offset = args.offset ?? 0;
    const limit = Math.min(args.limit ?? defaultLimit, most);
    const page = found.slice(offset, offset + limit);
    stats.partial += page.length > 0 && page.length < from.length ? 1 : 0;
    return page;
  };

  const fieldResolver = (source: any, args: any, _: unknown, info: any) => {
    const { fieldName, parentType } = info;
    if (parentType.name === "Query") {
      const table = names.find(
        (name) =>
          fieldName === name ||
          fieldName === `${name}Count` ||
          fieldName === TABLES[name].single,
      )!;

      return fieldName === TABLES[table].single
        ? rows[table].find((row) => row.id === args.id)
        : fieldName === table
          ? list(table, rows[table], args)
          : rows[table].filter((r) => matches(table, r, args.where)).length;
    }

    const table = names.find((name) => TABLES[name].type === parentType.name)!;
    const relation = TABLES[table].relations[fieldName];
    if (!relation) {
      return (views[table]?.shown?.(source) ?? source)[fieldName];
    }

    const related = rows[relation.target].filter(
      (other) => source[relation.from] === other[relation.to],
    );

    const found = list(relation.target, related, args);
    return relation.many ? found : (found[0] ?? null);
  };

  const run = async (query: string, variableValues: Row = {}) => {
    const document = parse(query);
    const problems = validate(schema, document);
    if (problems.length) {
      throw new Error(`the query is wrong: ${problems.join("\n")}\n${query}`);
    }

    const { data, errors } = await execute({
      schema,
      document,
      variableValues,
      fieldResolver,
    });

    if (errors) {
      throw new Error(`the reference failed: ${errors.join("\n")}\n${query}`);
    }

    // objects without a prototype become plain ones
    return JSON.parse(JSON.stringify(data));
  };

  return { run, stats };
}

/**
 * The blog in Postgres, its rows, the statements it was sent, and a function
 * that makes a rumble instance for it.
 */
export async function makeBlog() {
  const rand = random();
  const db = await makeDBForTest(DDL, relations);

  // also of connections that are open already
  const statements: unknown[] = [];
  const seen = new WeakSet();
  db.$client.on("acquire", (client: any) => {
    if (!seen.has(client)) {
      const query = client.query.bind(client);
      seen.add(client);
      client.query = (...args: unknown[]) => {
        statements.push(args[0]);
        return query(...args);
      };
    }
  });

  const maybe = <T>(value: T) => (rand.chance(0.25) ? null : value);
  const shuffled = (length: number) => {
    const ranks = Array.from({ length }, (_, i) => i);
    for (let i = length - 1; i > 0; i--) {
      const j = rand.int(0, i);
      [ranks[i], ranks[j]] = [ranks[j]!, ranks[i]!];
    }

    return ranks;
  };

  const user = () => `u${rand.int(1, 10)}`;
  const blob = Buffer.from([1]);
  const rows = {
    users: shuffled(10).map((rank, i) => ({
      id: `u${i + 1}`,
      name: `User ${i + 1}`,
      age: maybe(rand.int(20, 23)),
      active: maybe(rand.chance(0.6)),
      rank,
    })),
    posts: shuffled(40).map((rank, i) => ({
      id: `p${i + 1}`,
      title: `Post ${i + 1}`,
      score: maybe(rand.int(0, 4)),
      published: maybe(rand.chance(0.6)),
      rank,
      ownerId: user(),
      editorId: maybe(user()),
    })),
    comments: shuffled(120).map((rank, i) => ({
      id: `c${i + 1}`,
      text: maybe(`Comment ${i + 1}`),
      likes: maybe(rand.int(0, 9)),
      draft: rand.chance(0.3),
      rank,
      postId: `p${rand.int(1, 40)}`,
      authorId: maybe(user()),
    })),
  };

  const withBlob = <T>(list: T[]) => list.map((row) => ({ ...row, blob }));
  await db.insert(users).values(withBlob(rows.users));
  await db.insert(posts).values(withBlob(rows.posts));
  await db.insert(comments).values(withBlob(rows.comments));

  /**
   * An instance on the blog that grants nothing yet.
   */
  const makeInstance = async (options: { defaultLimit?: number } = {}) => {
    const r = await rumble({
      ...options,
      db,
      context: () => ({ me: "" }),
      limits: {
        maxDepth: null,
        maxAliases: null,
        maxComplexity: null,
        maxDocumentBytes: null,
      },
    });

    for (const table of Object.keys(TABLES) as TableName[]) {
      r.implementObject({ table });
      r.implementQuery({ table });
      r.implementCount({ table });
    }

    return r;
  };

  return { rows, rand, statements, makeInstance };
}

/**
 * A value as a GraphQL literal. Sort directions are enum values.
 */
const literal = (value: unknown): string =>
  Array.isArray(value)
    ? `[${value.map(literal).join(", ")}]`
    : value !== null && typeof value === "object"
      ? `{ ${Object.entries(value)
          .map(([key, v]) => `${key}: ${literal(v)}`)
          .join(", ")} }`
      : value === "asc" || value === "desc"
        ? value
        : JSON.stringify(value);

type QueryOptions = {
  /**
   * How many levels of relations at most.
   */
  depth?: number;

  /**
   * How many times a query follows a relation at most.
   */
  size?: number;

  /**
   * Whether filters may ask for related rows.
   */
  relationFilters?: boolean;
};

/**
 * A random query over the blog with aliases, fragments, directives, variables
 * and the arguments of lists. Every list sorts by `rank` in the end, and each
 * object has its `id`. `withBlob` is the same query with the `blob` of the first
 * rows.
 */
export function randomQuery(
  rand: Random,
  { depth: deepest = 3, size = 8, relationFilters = true }: QueryOptions = {},
) {
  const variables: Row = {};
  const declared: string[] = [];
  const fragments: { name: string; type: string; keys: Set<string> }[] = [];
  const definitions: string[] = [];
  let left = size;
  let names = 0;
  const fresh = (prefix: string) => `${prefix}${++names}`;

  /**
   * The value as a literal, or as a variable of the type.
   */
  const argument = (value: unknown, type: string) => {
    if (rand.chance(0.6)) {
      return literal(value);
    }

    const name = fresh("v");
    variables[name] = value;
    declared.push(`$${name}: ${type}`);
    return `$${name}`;
  };

  const directive = () => {
    if (rand.chance(0.8)) {
      return "";
    }

    const kind = rand.pick(["skip", "include"]);
    return ` @${kind}(if: ${argument(rand.chance(0.5), "Boolean!")})`;
  };

  const condition = (table: TableName, level = 0): Row => {
    const { numbers, flags, relations } = TABLES[table];
    const nested = () => condition(table, level + 1);
    const choices: (() => Row)[] = [
      () => ({ [rand.pick(flags)]: { eq: rand.chance(0.6) } }),
      () => ({ [rand.pick(flags)]: { ne: rand.chance(0.6) } }),
      () => ({ rank: { [rand.pick(["gt", "lte"])]: rand.int(3, 30) } }),
      ...numbers.flatMap((name) => [
        () => ({ [name]: { in: [1, 2, 20, 22] } }),
        () => ({ [name]: { isNull: rand.chance(0.4) } }),
      ]),
    ];

    if (level < 2) {
      choices.push(
        () => ({ NOT: nested() }),
        () => ({ OR: [nested(), nested()] }),
        () => ({ AND: [nested(), nested()] }),
      );

      if (relationFilters) {
        const [name, { target }] = rand.pick(Object.entries(relations));
        choices.push(() => ({ [name]: condition(target, level + 1) }));
      }
    }

    return rand.pick(choices)();
  };

  const listArguments = (table: TableName) => {
    const { type, numbers } = TABLES[table];
    const order = Object.fromEntries(
      [...rand.some(numbers), "rank"].map((name) => [
        name,
        rand.pick(["asc", "desc"]),
      ]),
    );

    // the keys of a variable lose their order, so that one has a single key
    const input = `${type}OrderInputArgument`;
    const single = Object.keys(order).length === 1;
    const args = [
      `orderBy: ${single ? argument(order, input) : literal(order)}`,
    ];
    if (rand.chance(0.4)) {
      const where = argument(condition(table), `${type}WhereInputArgument`);
      args.push(`where: ${where}`);
    }

    if (rand.chance(0.5)) {
      args.push(`limit: ${argument(rand.int(0, 5), "Int")}`);
    }

    if (rand.chance(0.3)) {
      args.push(`offset: ${argument(rand.int(0, 3), "Int")}`);
    }

    return args;
  };

  /**
   * A selection of `table`. `taken` holds the relations by the names they have
   * in the response, as none may come twice in one object.
   */
  const selection = (table: TableName, level: number, taken: Set<string>) => {
    const { type, columns, relations } = TABLES[table];
    const parts = ["id"];
    for (const name of rand.some(columns)) {
      const alias = rand.chance(0.2) ? `${fresh("a")}: ` : "";
      parts.push(`${alias}${name}${directive()}`);
      if (rand.chance(0.1)) {
        parts.push(name);
      }
    }

    if (rand.chance(0.2)) {
      parts.push("__typename");
    }

    if (level < deepest) {
      for (const [name, relation] of Object.entries(relations)) {
        for (let i = rand.int(0, 2); i > 0 && left > 0; i--) {
          left--;
          const plain = !taken.has(name) && rand.chance(0.6);
          const key = plain ? name : fresh("r");
          taken.add(key);

          const args = relation.many ? listArguments(relation.target) : [];
          if (!relation.many && rand.chance(0.3)) {
            const where = condition(relation.target);
            const input = `${TABLES[relation.target].type}WhereInputArgument`;
            args.push(`where: ${argument(where, input)}`);
          }

          const inner = selection(relation.target, level + 1, new Set());
          parts.push(
            `${plain ? "" : `${key}: `}${name}${args.length ? `(${args.join(", ")})` : ""}${directive()} ${inner}`,
          );
        }
      }
    }

    // the same fields, partly through fragments
    const out: string[] = ["id"];
    for (const part of parts) {
      if (rand.chance(0.8)) {
        out.push(part);
      } else if (rand.chance(0.5)) {
        const on = rand.pick(["", ` on ${type}`]);
        out.push(`...${on}${directive()} { id ${part} }`);
      } else {
        const name = fresh("F");
        const known = part.match(/^(\w+)(?=[:(\s@{]|$)/)![1]!;
        const keys = new Set(taken.has(known) ? [known] : []);
        fragments.push({ name, type, keys });
        definitions.push(`fragment ${name} on ${type} { id ${part} }`);
        out.push(`...${name}${directive()}`);
      }
    }

    // a fragment of another place, when none of its relations is here already
    const reusable = fragments.filter(
      (f) => f.type === type && ![...f.keys].some((key) => taken.has(key)),
    );

    if (reusable.length && rand.chance(0.3)) {
      const { name, keys } = rand.pick(reusable);
      for (const key of keys) {
        taken.add(key);
      }

      out.push(`...${name}`);
    }

    return `{ ${out.join(" ")} }`;
  };

  const roots = Array.from({ length: rand.int(1, 2) }, () => {
    const table = rand.pick(Object.keys(TABLES) as TableName[]);
    const field = `${fresh("q")}: ${table}(${listArguments(table).join(", ")})`;
    return { field, fields: selection(table, 0, new Set()) };
  });

  const params = declared.length ? `(${declared.join(", ")})` : "";
  const document = (extra: string) =>
    [
      `query Random${params} {`,
      ...roots.map(({ field, fields }) => `${field} { ${extra} ...${fields} }`),
      "}",
      ...definitions,
    ].join("\n");

  return { query: document("id"), withBlob: document("blob"), variables };
}
