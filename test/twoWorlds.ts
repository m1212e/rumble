import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

// Two databases that are the same in everything Ada may see and differ in
// everything she may not: other rows, other values in hidden columns, other
// rows behind relations she can't follow. Hidden texts all contain "secret".

const team = pg.pgTable("team", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  budget: pg.integer(),
});

const person = pg.pgTable("person", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  email: pg.text(),
  salary: pg.integer(),
  teamId: pg.text(),
});

const note = pg.pgTable("note", {
  id: pg.text().primaryKey(),
  title: pg.text().notNull(),
  body: pg.text(),
  rank: pg.integer(),
  tags: pg.text().array(),
  published: pg.boolean(),
  ownerId: pg.text(),
});

const comment = pg.pgTable("comment", {
  id: pg.text().primaryKey(),
  text: pg.text().notNull(),
  score: pg.integer(),
  noteId: pg.text(),
  authorId: pg.text(),
});

const badge = pg.pgTable("badge", {
  id: pg.text().primaryKey(),
  label: pg.text().notNull(),
  personId: pg.text(),
});

const vault = pg.pgTable("vault", {
  id: pg.text().primaryKey(),
  code: pg.text().notNull(),
  personId: pg.text(),
});

const tables = { team, person, note, comment, badge, vault };

const relations = defineRelations(tables, (r) => ({
  team: { members: r.many.person({ from: r.team.id, to: r.person.teamId }) },
  person: {
    team: r.one.team({ from: r.person.teamId, to: r.team.id }),
    notes: r.many.note({ from: r.person.id, to: r.note.ownerId }),
    comments: r.many.comment({ from: r.person.id, to: r.comment.authorId }),
    badges: r.many.badge({ from: r.person.id, to: r.badge.personId }),
    vaults: r.many.vault({ from: r.person.id, to: r.vault.personId }),
  },
  note: {
    owner: r.one.person({ from: r.note.ownerId, to: r.person.id }),
    comments: r.many.comment({ from: r.note.id, to: r.comment.noteId }),
  },
  comment: {
    note: r.one.note({ from: r.comment.noteId, to: r.note.id }),
    author: r.one.person({ from: r.comment.authorId, to: r.person.id }),
  },
  badge: { person: r.one.person({ from: r.badge.personId, to: r.person.id }) },
  vault: { person: r.one.person({ from: r.vault.personId, to: r.person.id }) },
}));

const ddl = `
  create extension if not exists pg_trgm schema public;
  create table team (id text primary key, name text not null, budget integer);
  create table person (id text primary key, name text not null, email text, salary integer, "teamId" text);
  create table note (id text primary key, title text not null, body text, rank integer, tags text[], published boolean, "ownerId" text);
  create table comment (id text primary key, text text not null, score integer, "noteId" text, "authorId" text);
  create table badge (id text primary key, label text not null, "personId" text);
  create table vault (id text primary key, code text not null, "personId" text);
`;

type World = "a" | "b";

/**
 * The rows of one world. `secret` and `number` give another value in each, and
 * `either(a, b)` one of two.
 */
function rowsOf(world: World) {
  let n = 0;
  const secret = (word = "note") => `${word} secret ${world}${n++}`;
  const number = () => (world === "a" ? (n++ * 7) % 11 : (n++ * 5 + 3) % 11);
  const either = <T>(a: T, b: T) => (world === "a" ? a : b);

  return {
    team: [
      { id: "red", name: "Red", budget: number() },
      { id: "blue", name: secret("Blue"), budget: number() },
      { id: either("green", "gold"), name: secret("Red"), budget: null },
    ],
    person: [
      // Ada herself, her team, and people she can't see
      { id: "ada", name: "Ada", email: "ada@x", salary: 5, teamId: "red" },
      {
        id: "bob",
        name: "Bob",
        email: secret("bob@x"),
        salary: number(),
        teamId: "red",
      },
      {
        id: "cyd",
        name: "Cyd",
        email: either(null, secret("cyd@x")),
        salary: either(5, null),
        teamId: "red",
      },
      {
        id: "dan",
        name: secret("Dan"),
        email: secret("dan@x"),
        salary: number(),
        teamId: "blue",
      },
      {
        id: "eve",
        name: secret("Eve"),
        email: null,
        salary: number(),
        teamId: null,
      },
      {
        id: either("fay", "gus"),
        name: secret("Ada"),
        email: "ada@x",
        salary: 5,
        teamId: either("blue", "gold"),
      },
    ],
    note: [
      // her own, whatever their state
      ownNote("n1", "alpha plan", 1, true, ["x", "y"]),
      ownNote("n2", "beta plan", 2, false, []),
      ownNote("n3", "gamma list", 3, null, null),
      // published by others: all but the body and the tags
      publishedNote("n4", "alpha list", 4, "bob"),
      publishedNote("n5", "beta list", 2, "dan"),
      publishedNote("n6", "delta plan", null, null),
      publishedNote("n7", "gamma plan", 1, "cyd"),
      // not published: nothing at all
      hiddenNote("h1", "bob", false),
      hiddenNote("h2", null, either(false, null)),
      hiddenNote("h3", "dan", null),
      hiddenNote(either("h4", "h5"), "bob", false),
      hiddenNote(either("h6", "h7"), either("cyd", null), false),
    ],
    comment: [
      // on notes she can read: all but the score and who wrote them
      othersComment("c1", "alpha remark", "n1"),
      othersComment("c2", "beta remark", "n2"),
      othersComment("c3", "gamma remark", "n4"),
      othersComment("c4", "alpha reply", "n5"),
      othersComment("c5", "delta reply", "n4"),
      // her own, in full, one of them on a note she can't read
      ownComment("c6", "beta reply", 6, "n4"),
      ownComment("c7", "gamma reply", 7, "h1"),
      ownComment("c8", "alpha note", 8, null),
      // on notes she can't read, or on none
      hiddenComment("d1", "h1"),
      hiddenComment("d2", "h2"),
      hiddenComment("d3", null),
      hiddenComment(either("d4", "d5"), "h3"),
    ],
    badge: ["ada", "bob", "dan", "ada", null].map((personId, i) => ({
      id: `b${i + 1}`,
      label: `badge ${5 - i}`,
      personId,
    })),
    vault: ["ada", "bob", "dan", either("ada", "cyd")].map((personId, i) => ({
      id: `v${i + either(1, 2)}`,
      code: secret("vault"),
      personId,
    })),
  };

  function ownNote(
    id: string,
    title: string,
    rank: number,
    published: boolean | null,
    tags: string[] | null,
  ) {
    const body = `body of ${title}`;
    return { id, title, body, rank, tags, published, ownerId: "ada" };
  }

  function publishedNote(
    id: string,
    title: string,
    rank: number | null,
    ownerId: string | null,
  ) {
    const hidden = { body: secret("body"), tags: ["x", secret("tag")] };
    return { id, title, rank, published: true, ownerId, ...hidden };
  }

  function hiddenNote(
    id: string,
    ownerId: string | null,
    published: boolean | null,
  ) {
    const title = secret(either("alpha", "beta"));
    const hidden = { body: secret("body"), tags: ["y"], rank: number() };
    return { id, title, published, ownerId, ...hidden };
  }

  function othersComment(id: string, text: string, noteId: string) {
    const authorId = either("bob", n % 2 === 0 ? "cyd" : "dan");
    return { id, text, noteId, score: number(), authorId };
  }

  function ownComment(
    id: string,
    text: string,
    score: number,
    noteId: string | null,
  ) {
    return { id, text, score, noteId, authorId: "ada" };
  }

  function hiddenComment(id: string, noteId: string | null) {
    const text = secret(either("alpha", "gamma"));
    return { id, text, noteId, score: number(), authorId: either("bob", null) };
  }
}

export type TableName = keyof typeof tables;

export async function makeWorld(world: World) {
  const db = await makeDBForTest(ddl, relations);
  const rows = rowsOf(world);

  for (const name of Object.keys(tables) as TableName[]) {
    await db.insert(tables[name]).values(rows[name] as any);
  }

  // Postgres takes tables without statistics for large ones, and plans that long
  await db.execute("analyze team, person, note, comment, badge, vault");

  const reported: string[] = [];
  const r = await rumble({
    db,
    rest: true,
    mcp: true,
    search: true,
    limits: { maxDepth: 12, maxAliases: 30 },
    onError: (message) => reported.push(message),
    context: (request) => ({ user: request.headers.get("x-user") ?? "ada" }),
  });

  for (const name of Object.keys(tables) as TableName[]) {
    (r as any).abilities[name]
      .allow("read")
      .when(({ context }: any) => (context.user === "admin" ? "allow" : null));

    r.implementObject({ table: name });
    r.implementQuery({ table: name });
    r.implementCount({ table: name });
  }

  r.abilities.team.allow("read").when(({ context: { user } }) => ({
    where: { members: { id: user } },
    columns: ["id", "name"],
  }));

  r.abilities.person.allow("read").when(({ context: { user } }) => ({
    where: { team: { members: { id: user } } },
    columns: ["id", "name", "teamId"],
  }));

  r.abilities.person
    .allow("read")
    .when(({ context: { user } }) => ({ where: { id: user } }));

  r.abilities.note.allow("read").when({
    where: { published: true },
    columns: { body: false, tags: false },
  });

  r.abilities.note
    .allow("read")
    .when(({ context: { user } }) => ({ where: { ownerId: user } }));

  r.abilities.comment.allow("read").when(({ context: { user } }) => ({
    where: { note: { OR: [{ published: true }, { ownerId: user }] } },
    columns: ["id", "text", "noteId"],
  }));

  r.abilities.comment
    .allow("read")
    .when(({ context: { user } }) => ({ where: { authorId: user } }));

  r.abilities.badge.allow("read").when({ limit: 3 });

  return { r, db, rows, reported };
}
