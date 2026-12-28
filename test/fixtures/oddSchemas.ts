// Starts rumble with one of the schemas below, asks it for rows, and prints
// what Drizzle reads, rumble's answer or error, and whether the engine still
// works afterwards.
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../../lib/ts";
import { makeDBForTest } from "../db/db";

const id = () => pg.integer().primaryKey();

/**
 * By name: the tables, their SQL and a query.
 */
const CASES: Record<string, [Record<string, any>, string, string]> = {
  keyOfTwoColumns: [
    {
      rooms: pg.pgTable(
        "rooms",
        { floor: pg.integer(), door: pg.integer() },
        (t) => [pg.primaryKey({ columns: [t.floor, t.door] })],
      ),
    },
    `create table rooms (floor integer, door integer, primary key (floor, door));
     insert into rooms values (1, 2);`,
    "{ rooms { floor door } }",
  ],

  pluralNames: [
    {
      post: pg.pgTable("post", { id: id() }),
      posts: pg.pgTable("posts", { id: id() }),
    },
    `create table post (id integer primary key);
     create table posts (id integer primary key);`,
    "{ posts { id } }",
  ],

  columnNamedLikeAnOperator: [
    { gates: pg.pgTable("gates", { id: id(), AND: pg.text() }) },
    `create table gates (id integer primary key, "AND" text);
     insert into gates values (1, 'and');`,
    "{ gates { id AND } }",
  ],

  twoObjectsOfOneTable: [
    {
      users: pg.pgTable("users", { id: id(), email: pg.text() }),
      people: pg.pgTable("users", { id: id() }),
    },
    `create table users (id integer primary key, email text);
     insert into users values (1, 'a@b.de');`,
    "{ users { id email } people { id } }",
  ],
};

async function answer(tables: Record<string, any>, db: any, query: string) {
  const r: any = await rumble({ db });

  for (const table of Object.keys(tables)) {
    r.abilities[table].allow("read");
    r.implementObject({ table, refName: `${table}Row` });
    r.implementQuery({ table });
  }

  return r.execute({ query }, {});
}

const settled = (promise: Promise<unknown>) =>
  promise.then(
    (answer) => ({ answer }),
    (error) => ({ error: `${error.message}` }),
  );

const [tables, ddl, query] = CASES[process.argv[2]!]!;
const db: any = await makeDBForTest(
  ddl,
  defineRelations(tables, () => ({})),
);
const drizzle: Record<string, unknown> = {};
for (const table of Object.keys(tables)) {
  drizzle[table] = await db.query[table].findMany();
}

const outcome = await settled(answer(tables, db, query));

const plain = { plain: pg.pgTable("plain", { id: id() }) };
const after = await settled(
  answer(
    plain,
    await makeDBForTest(
      "create table plain (id integer primary key)",
      defineRelations(plain, () => ({})),
    ),
    "{ plains { id } }",
  ),
);

console.log(JSON.stringify({ drizzle, ...outcome, after }));
process.exit(0);
