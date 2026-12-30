// The generated client never shows one user what the API answered another: not
// on a server that answers many at once, nor on a page whose user changes.

import { afterAll, afterEach, beforeAll, expect, spyOn, test } from "bun:test";
import { mkdtemp, rm } from "node:fs/promises";
import { join } from "node:path";
import { Client } from "@urql/core";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../../lib/ts";
import {
  ExportedClient,
  ResettableClient,
  sourceFor,
} from "../../lib/ts/client/resettable";
import { makeDBForTest } from "../db/db";
import { serve } from "../serve";
import { until } from "../until";

const secrets = pg.pgTable("secrets", {
  id: pg.text().primaryKey(),
  owner: pg.text().notNull(),
  text: pg.text().notNull(),
});

let r: any;
let server: Awaited<ReturnType<typeof serve>>;
let dir: string;
let generated: any;

/**
 * Holds back the answers to a user.
 */
const held = new Map<string, Promise<void>>();

beforeAll(async () => {
  const db = await makeDBForTest(
    `create table secrets (id text primary key, owner text not null, text text not null);
     insert into secrets values ('1', 'ada', 'of Ada'), ('2', 'bob', 'of Bob');`,
    defineRelations({ secrets }, () => ({})),
  );

  r = await rumble({
    db,
    subscriptionDebounceMs: 0,
    context: (request: Request) => ({ user: request.headers.get("user") }),
  });

  r.abilities.secrets
    .allow("read")
    .when(({ context }: any) => ({ where: { owner: context.user } }));
  r.implementObject({ table: "secrets" });
  r.implementQuery({ table: "secrets" });

  r.mutationField("login", { type: "String", resolve: () => "welcome" });

  server = await serve(async (request) => {
    const response = await r.handle(request);
    await held.get(request.headers.get("user") ?? "");
    return response;
  });

  // inside the package, so the generated code finds its dependencies
  dir = await mkdtemp(join(import.meta.dir, ".generated-"));
  await r.clientCreator({
    outputPath: dir,
    apiUrl: `${server.url}/graphql`,
    rumbleImportPath: join(import.meta.dir, "../../lib/ts/client/index.ts"),
  });

  generated = await import(join(dir, "client.ts"));
});

afterEach(() => {
  held.clear();
  delete (globalThis as any).document;
});

afterAll(async () => {
  server.stop();
  await r.close();
  await rm(dir, { recursive: true, force: true });
});

const as = (user: string) => ({ fetchOptions: { headers: { user } } });

/**
 * A client whose requests are those of `session.user`, as with a cookie.
 */
function browser() {
  const session = { user: "ada" };
  const client = generated.createClient({
    fetchOptions: () => ({ headers: { user: session.user } }),
  });

  return { client, session };
}

const textsOf = (rows: any) => rows?.map((row: any) => row.text);
const selection = { id: true, text: true };

test("visitors with the same query at the same moment get their own answers", async () => {
  const users = ["ada", "bob", "ada", "bob"];
  const answers = await Promise.all(
    users.map((user) =>
      generated.createClient(as(user)).query.secrets(selection),
    ),
  );

  expect(answers.map(textsOf)).toEqual([
    ["of Ada"],
    ["of Bob"],
    ["of Ada"],
    ["of Bob"],
  ]);
});

test("without a page, the exported client shares nothing between its requests", async () => {
  const { client, defaultOptions } = generated;
  const users = ["ada", "bob"];
  defaultOptions.fetchOptions = () => ({ headers: { user: users.shift() } });

  const answers = [
    client.query.secrets(selection),
    client.query.secrets(selection),
  ];

  expect((await Promise.all(answers)).map(textsOf)).toEqual([
    ["of Ada"],
    ["of Bob"],
  ]);
});

test("on a page, the exported client joins equal requests and keeps a cache", async () => {
  (globalThis as any).document = {};
  const { client, defaultOptions } = generated;
  let requests = 0;
  defaultOptions.fetchOptions = () => {
    requests += 1;
    return { headers: { user: "ada" } };
  };

  await Promise.all([
    client.query.secrets(selection),
    client.query.secrets(selection),
  ]);

  expect(requests).toBe(1);
});

test("the exported client on an urql client of the app warns on a server", () => {
  const warn = spyOn(console, "warn").mockImplementation(() => {});
  try {
    const own = new Client({ url: "http://localhost", exchanges: [] });
    const exported = new ExportedClient(own);
    (globalThis as any).document = {};
    expect(sourceFor(exported).current).toBe(own);
    delete (globalThis as any).document;
    const options = { url: "http://localhost", exchanges: [] };
    const apart = new ResettableClient(options, { isForBrowser: true });
    sourceFor(new ExportedClient(apart));
    // one the app made itself may be for one request, or for one user
    sourceFor(own);
    expect(warn).not.toHaveBeenCalled();

    expect(sourceFor(exported).current).toBe(own);
    sourceFor(exported);
    expect(warn).toHaveBeenCalledTimes(1);
    expect(warn.mock.calls[0]?.[0]).toContain("Call `createClient`");

    sourceFor(new ExportedClient(new ResettableClient(options)));
    expect(warn).toHaveBeenCalledTimes(2);
  } finally {
    warn.mockRestore();
  }
});

test("after a reset, a result starts with the new user's data", async () => {
  const { client, session } = browser();
  const rows = await client.query.secrets(selection);
  expect(textsOf(rows)).toEqual(["of Ada"]);

  session.user = "bob";
  client.reset();

  const seen: string[][] = [];
  const stops = [rows, client.query.secrets(selection)].map((result) =>
    result.subscribe((now: any) => seen.push(textsOf(now))),
  );

  await until(() => seen.length === 2);
  expect(seen).toEqual([["of Bob"], ["of Bob"]]);
  for (const stop of stops) {
    stop();
  }
});

test("an answer to the old user that comes late is dropped, and its request made again", async () => {
  const { client, session } = browser();
  const { promise, resolve } = Promise.withResolvers<void>();
  held.set("ada", promise);

  const asked = client.query.secrets(selection);
  await new Promise((done) => setTimeout(done, 50));
  session.user = "bob";
  client.reset();
  resolve();

  expect(textsOf(await asked)).toEqual(["of Bob"]);
  expect(textsOf(await client.query.secrets(selection))).toEqual(["of Bob"]);
});

test("open subscriptions go on as the new user", async () => {
  const { client, session } = browser();
  const rows = await client.subscribe.secrets(selection);
  const seen: string[][] = [];
  const stop = rows.subscribe((now: any) => seen.push(textsOf(now)));
  await until(() => seen.length === 1);

  session.user = "bob";
  client.reset();

  // who joins before the new answer doesn't get the old one either
  const joined: string[][] = [];
  const stopJoined = rows.subscribe((now: any) => joined.push(textsOf(now)));
  await until(() => joined.length === 1);

  expect(joined).toEqual([["of Bob"]]);
  expect(seen).toEqual([["of Ada"], ["of Bob"]]);

  // what the app holds is current, too, which is what Svelte reads
  expect(textsOf(rows)).toEqual(["of Bob"]);
  await until(() => r.activeSubscriptions() === 1);

  stop();
  stopJoined();
  await until(() => r.activeSubscriptions() === 0);
});

test("a mutation on its way when the client is reset still gives its answer", async () => {
  const { client } = browser();
  const { promise, resolve } = Promise.withResolvers<void>();
  held.set("ada", promise);

  const login = client.mutate.login();
  await new Promise((done) => setTimeout(done, 50));
  client.reset();
  resolve();
  expect(await login).toBe("welcome");
});
