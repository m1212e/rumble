import { describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { defineRelations, eq } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import {
  emailAddress,
  phoneNumber,
  RumbleError,
  rumble,
  scalar,
} from "../lib/ts";
import { makeDBForTest } from "./db/db";

const Slug = scalar("Slug", {
  description: "A lowercase name for URLs.",
  parse: (value) => {
    const slug = String(value).trim().toLowerCase().replaceAll(" ", "-");
    if (!slug) {
      throw new RumbleError("a slug can't be empty");
    }

    return slug;
  },
});

/**
 * Euros for clients, cents in the database and for resolvers.
 */
const Euros = scalar("Euros", {
  parse: (value) => Math.round(Number(value) * 100),
  serialize: (cents) => cents / 100,
  jsonSchema: { type: "number", multipleOf: 0.01 },
});

const members = pg.pgTable("members", {
  id: Slug.column().primaryKey(),
  email: emailAddress().notNull(),
  phone: phoneNumber("mobile"),
  balance: Euros.column({ sqlType: "integer" }).notNull(),
  tags: Slug.column({ sqlType: "varchar(20)" }).array(),
});

describe("scalars of columns", async () => {
  const db = await makeDBForTest(
    `create table members (id text primary key, email text not null, mobile text,
       balance integer not null, tags varchar(20)[]);
     insert into members values
       ('ada', 'ada@example.org', '+4915123456789', 1250, '{a-b,c}'),
       ('old', 'NOT AN ADDRESS', null, 5, null);`,
    defineRelations({ members }, () => ({ members: {} })),
  );

  const r = await rumble({ db, rest: true, apiDocs: true });
  r.abilities.members.allow(["read", "create", "update"]);
  const Member = r.implementObject({ table: "members" });
  r.implementQuery({ table: "members" });

  r.mutationField("join", {
    type: Member,
    nullable: true,
    args: { email: "EmailAddress", slug: Slug, balance: Euros },
    resolve: ({ args: { email, slug, balance }, guarded }) =>
      guarded.members.insert({
        id: slug,
        email,
        balance,
        tags: ["New Here"],
      }),
  });

  r.queryField("double", {
    type: Euros,
    args: { id: "ID" },
    resolve: async ({ args: { id }, guarded }) => {
      const member = await guarded.members.findFirstOrThrow({ where: { id } });
      return member.balance * 2;
    },
  });

  const typed = (value: unknown) => `${typeof value}: ${value}`;
  r.queryField("cents", {
    type: "String",
    args: {
      of: scalar("Raw", { parse: typed, jsonSchema: { type: "number" } }),
    },
    resolve: ({ args }) => args.of,
  });

  r.queryField("slug", {
    type: "String",
    args: { of: scalar("RawText", { parse: typed }) },
    resolve: ({ args }) => args.of,
  });

  const run = (query: string) => r.execute({ query }, {}) as Promise<any>;

  const ids = async (where: string) => {
    const { data, errors } = await run(
      `{ members(where: { ${where} }, orderBy: { id: asc }) { id } }`,
    );

    return errors?.[0].message ?? data.members.map((m: any) => m.id);
  };

  test("the schema and the rows show them", async () => {
    const sdl = r.sdl();
    for (const line of [
      // a key stays an `ID`
      "\tid: ID!",
      "\temail: EmailAddress!",
      "\tphone: PhoneNumber",
      "\tbalance: Euros!",
      "\ttags: [Slug!]",
      "\temail: EmailAddressWhereInputArgument",
      "\ttags: SlugArrayWhereInputArgument",
      '"""\nA lowercase name for URLs.\n"""\nscalar Slug',
    ]) {
      expect(sdl).toContain(line);
    }

    const { data } = await run(
      "{ members(orderBy: { id: asc }) { id email phone balance tags } }",
    );

    expect(data.members).toEqual([
      {
        id: "ada",
        email: "ada@example.org",
        phone: "+4915123456789",
        balance: 12.5,
        tags: ["a-b", "c"],
      },
      // what the database holds is not checked
      {
        id: "old",
        email: "NOT AN ADDRESS",
        phone: null,
        balance: 0.05,
        tags: null,
      },
    ]);
  });

  test("filters of clients check and convert", async () => {
    for (const [where, expected] of [
      [`email: { eq: "Ada@Example.org" }`, ["ada"]],
      [`email: { in: ["ADA@example.org", "eve@example.org"] }`, ["ada"]],
      [`email: { ilike: "%NOT AN%" }`, ["old"]],
      [`phone: { eq: "+49 151 23456789" }`, ["ada"]],
      [`phone: { isNull: true }`, ["old"]],
      [`balance: { gte: 12.5 }`, ["ada"]],
      [`balance: { lt: 12.5 }`, ["old"]],
      [`tags: { arrayContains: ["A B"] }`, ["ada"]],
      [`email: { eq: "ada" }`, "Invalid email address: ada"],
      [`tags: { arrayContains: ["x", " "] }`, "a slug can't be empty"],
    ] as const) {
      expect(await ids(where)).toEqual(expected as any);
    }
  });

  test("arguments, writes and results share the scalar", async () => {
    const joined = await run(
      `mutation { join(email: "Eve@Example.org", slug: "Eve", balance: 0.07) { id email balance tags } }`,
    );

    expect(joined.errors).toBeUndefined();
    expect(joined.data.join).toEqual({
      id: "eve",
      email: "eve@example.org",
      balance: 0.07,
      tags: ["new-here"],
    });

    expect((await run(`{ double(id: "ada") }`)).data.double).toBe(25);
    await db.delete(members).where(eq(members.id, "eve"));
  });

  test("your own Drizzle queries check their values, too", async () => {
    const found = await db
      .select()
      .from(members)
      .where(eq(members.email, "ADA@example.org"));

    // what you work with is what the database holds
    expect(found).toMatchObject([{ id: "ada", balance: 1250 }]);
    expect(
      await db.query.members.findFirst({ where: { balance: 1250 } }),
    ).toMatchObject({ id: "ada", tags: ["a-b", "c"] });

    expect(() =>
      db.select().from(members).where(eq(members.email, "ada")).toSQL(),
    ).toThrow("Invalid email address: ada");
  });

  test("REST describes them", async () => {
    const { paths, components } = r.openapi() as any;
    const { Euros, Slug, EmailAddress, EurosWhereInputArgument } =
      components.schemas;

    expect(Euros).toEqual({ type: "number", multipleOf: 0.01 });
    // the type of its columns
    expect(Slug).toEqual({
      type: "string",
      description: "A lowercase name for URLs.",
    });

    expect(EmailAddress.type).toBe("string");
    expect(EurosWhereInputArgument.properties.eq).toEqual({
      $ref: "#/components/schemas/Euros",
    });

    const [parameter] = paths["/api/cents"].get.parameters;
    expect(parameter.schema).toEqual({ $ref: "#/components/schemas/Raw" });
  });

  test("the generated client has their types", async () => {
    const outputPath = await mkdtemp(join(tmpdir(), "rumble-scalars-"));
    await r.clientCreator({ outputPath });
    const code = await readFile(join(outputPath, "client.ts"), "utf8");
    await rm(outputPath, { recursive: true });

    expect(code).toContain("export type Euros = number;");
    expect(code).toContain("export type Slug = string;");
    // nothing says what it is
    expect(code).toContain("export type RawText = unknown;");
  });

  test("the GraphQL schema tells what they look like", async () => {
    const { data } = await run(
      `{ __type(name: "Euros") { specifiedByURL } raw: __type(name: "RawText") { specifiedByURL } }`,
    );

    const url = data.__type.specifiedByURL;
    expect(r.sdl()).toContain(`scalar Euros @specifiedBy(url: "${url}")`);
    expect(await (await fetch(url)).json()).toEqual({
      type: "number",
      multipleOf: 0.01,
    });

    expect(data.raw.specifiedByURL).toBeNull();
  });

  test("query strings hold the type they are described with", async () => {
    const get = async (url: string) =>
      (await r.handle(new Request(`http://localhost/api/${url}`))).json();

    expect(await get("cents?of=12.5")).toBe("number: 12.5");
    expect(await get("cents?of=many")).toBe("string: many");
    expect(await get("slug?of=12")).toBe("string: 12");
  });
});

test("two scalars of one name are refused", async () => {
  const parse = (value: unknown) => String(value);
  const pages = pg.pgTable("pages", {
    id: pg.text().primaryKey(),
    a: scalar("Same", { parse }).column(),
    b: scalar("Same", { parse }).column(),
  });

  const db = await makeDBForTest(
    "create table pages (id text primary key, a text, b text)",
    defineRelations({ pages }, () => ({ pages: {} })),
  );

  expect(rumble({ db })).rejects.toThrow(
    new RumbleError(
      'rumble: two scalars are called "Same", rename one of them',
    ),
  );
});
