import { describe, expect, test } from "bun:test";
import { normalizePhoneNumber, RumbleError, rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

// Ported from phoneNumber.test.ts, plus the built-in scalars end to end.

describe("normalizePhoneNumber", () => {
  test("returns the E.164 form", () => {
    expect(normalizePhoneNumber("+4915123456789")).toBe("+4915123456789");
    expect(normalizePhoneNumber("+49 (151) 234-56789")).toBe("+4915123456789");
  });

  test("rejects", () => {
    for (const bad of [12345, "015123456789", "+491", "not a phone"]) {
      expect(() => normalizePhoneNumber(bad)).toThrow(RumbleError);
    }
  });
});

describe("built-in scalars in GraphQL", async () => {
  const { db } = await makeSeededDBInstanceForTest();
  const r = await rumble({ db });
  r.queryField("echo", {
    type: "String",
    args: {
      email: { type: "EmailAddress", nullable: true },
      phone: { type: "PhoneNumber", nullable: true },
      name: { type: "PersonName", nullable: true },
    },
    resolve: ({ args }) => JSON.stringify(args),
  });

  r.queryField("contact", {
    type: "EmailAddress",
    nullable: true,
    args: { raw: "String" },
    resolve: ({ args }) => args.raw,
  });

  r.queryField("phones", {
    type: ["PhoneNumber"],
    resolve: () => ["+49 (151) 234-56789", "+4915123456789"],
  });

  const run = (query: string, variables?: Record<string, unknown>) =>
    r.execute({ query, variables }, {}) as Promise<any>;

  test("arguments arrive normalized", async () => {
    const res = await run(
      `{ echo(email: "Jane@Example.COM", phone: "+49 (151) 234-56789", name: "  Marie – Claire ") }`,
    );

    expect(res.errors).toBeUndefined();

    expect(JSON.parse(res.data.echo)).toEqual({
      email: "jane@example.com",
      phone: "+4915123456789",
      name: "Marie-Claire",
    });
  });

  test("variables too", async () => {
    const res = await run(`query ($e: EmailAddress) { echo(email: $e) }`, {
      e: "A@B.DE",
    });

    expect(JSON.parse(res.data.echo)).toEqual({ email: "a@b.de" });
  });

  test("invalid arguments are rejected with the scalar's message", async () => {
    const res = await run(`{ echo(email: "nope") }`);
    expect(res.errors[0].message).toMatch(/Invalid email address/);
  });

  test("outputs are normalized and checked", async () => {
    expect((await run(`{ contact(raw: "X@Y.Z") }`)).data.contact).toBe("x@y.z");

    expect((await run(`{ phones }`)).data.phones).toEqual([
      "+4915123456789",
      "+4915123456789",
    ]);

    const bad = await run(`{ contact(raw: "nope") }`);
    expect(bad.errors[0].message).toMatch(/Invalid email address/);
  });

  test("the scalars are in the schema", () => {
    const sdl = r.sdl();
    for (const name of ["EmailAddress", "PhoneNumber", "PersonName"]) {
      expect(sdl).toContain(`scalar ${name}`);
    }

    expect(sdl).toContain("input AddressInput");
    expect(sdl).toContain("type Address");
  });
});
