// `bytea` columns: base64 for clients, a `Buffer` for the app.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { insideResolver } from "./insideResolver";

const own = pg.customType<{ data: string; driverData: Buffer }>({
  dataType: () => "bytea",
  toDriver: (text) => Buffer.from(text, "utf8"),
  fromDriver: (bytes) => bytes.toString("utf8"),
});

const files = pg.pgTable("files", {
  hash: pg.bytea().primaryKey(),
  body: pg.bytea(),
  parts: pg.bytea().array(),
  text: own(),
});

// long enough for Postgres to break its base64 into lines
const body = Buffer.from(Array.from({ length: 100 }, (_, i) => i * 7));
const hash = Buffer.from([0, 255]);

describe("bytes", async () => {
  const db = await makeDBForTest(
    `create table files (hash bytea primary key, body bytea, parts bytea[], text bytea);
     insert into files (hash) values ('\\x');`,
    defineRelations({ files }, () => ({})),
  );

  const r: any = await rumble({ db });
  r.abilities.files.allow(["read", "create", "update", "delete"]);
  r.implementObject({ table: "files" });
  r.implementQuery({ table: "files" });
  const resolver = insideResolver(r);
  const written = { hash, body, parts: [hash, body], text: "hé" };

  const insert = () =>
    resolver((guarded) => guarded.files.insert(written)) as Promise<any>;

  const remove = () =>
    resolver((guarded) => guarded.files.delete({ where: { hash } }));

  const ask = async (query: string, variables = {}) => {
    const { data, errors } = await r.execute({ query, variables }, {});
    expect(errors).toBeUndefined();
    return data;
  };

  test("a resolver writes and reads buffers", async () => {
    expect(await insert()).toEqual(written);
    const read = await resolver((guarded) =>
      guarded.files.findFirst({ where: { hash } }),
    );
    expect(read).toEqual(written);
    await remove();
  });

  test("a table with bytes as its key is updated and deleted by it", async () => {
    await insert();
    const updated = await resolver((guarded) =>
      guarded.files.updateOne({ where: { hash }, set: { body: null } }),
    );
    expect(updated).toEqual({ ...written, body: null });
    expect(await remove()).toHaveLength(1);
  });

  test("clients read base64 and filter by it", async () => {
    await insert();
    const base64 = body.toString("base64");
    const { files } = await ask(
      "query ($body: String) { files(where: { body: { eq: $body } }) { hash body parts } }",
      { body: base64 },
    );

    expect(files).toEqual([
      { hash: "AP8=", body: base64, parts: ["AP8=", base64] },
    ]);

    const both = '{ files(where: { hash: { in: ["AP8=", ""] } }) { hash } }';
    expect((await ask(both)).files).toHaveLength(2);
    await remove();
  });

  test("a filter with other text is a mistake of the client", async () => {
    const { errors } = await r.execute(
      { query: '{ files(where: { body: { eq: "%" } }) { hash } }' },
      {},
    );
    expect(errors[0].extensions.code).toBe("BAD_REQUEST");
  });
});
