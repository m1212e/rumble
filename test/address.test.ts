import { describe, expect, test } from "bun:test";
import { type DocumentNode, parse, print } from "graphql";
import { rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

// Ported from address.test.ts. A failed validation leaves the field null
// (the TS package nulled all of `data`); the custom `validationError`
// formatter is gone: messages name the field, e.g. "postalCode: ...".

async function makeAddressTestInstance(db: any, userId: string) {
  const r = await rumble({
    db,
    context: () => ({ userId }),
  });

  r.queryField("ping", {
    type: "String",
    nullable: true,
    resolve: () => "pong",
  });

  r.mutationField("submitAddress", {
    type: "Address",
    nullable: true,
    args: { address: "AddressInput" },
    resolve: ({ args }) => args.address,
  });

  return {
    executor: ({
      document,
      variables,
    }: {
      document: DocumentNode;
      variables?: Record<string, unknown>;
    }) => r.execute({ query: print(document), variables }, { userId }),
  };
}

const SUBMIT_ADDRESS = /* GraphQL */ `
  mutation SubmitAddress($address: AddressInput!) {
    submitAddress(address: $address) {
      streetAddress
      locality
      region
      postalCode
      countryCode
    }
  }
`;

describe("Address / AddressInput", () => {
  test("accepts a valid, complete address for a country", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "Invalidenstraße 116",
          locality: "Berlin",
          postalCode: "10115",
          countryCode: "DE",
        },
      },
    });

    expect(res.errors).toBeUndefined();

    expect(res.data.submitAddress).toEqual({
      streetAddress: "Invalidenstraße 116",
      locality: "Berlin",
      region: null,
      postalCode: "10115",
      countryCode: "DE",
    });
  });

  test("normalizes case and stray whitespace instead of rejecting", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "  1 Infinite Loop  \n\n  ",
          locality: "  Cupertino  ",
          region: "  ca  ",
          postalCode: "  95014  ",
          countryCode: " us ",
        },
      },
    });

    expect(res.errors).toBeUndefined();

    expect(res.data.submitAddress).toEqual({
      streetAddress: "1 Infinite Loop",
      locality: "Cupertino",
      region: "CA",
      postalCode: "95014",
      countryCode: "US",
    });
  });

  test("rejects an address missing countryCode at the GraphQL level", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "somewhere",
        },
      },
    });

    // GraphQL's own input-coercion rejects this before our validator ever runs, since
    // countryCode is a required (non-null) field on AddressInput — the exact wording is
    // graphql-js's, not ours, so just assert the request was rejected.
    expect(res.data?.submitAddress).toBeFalsy();
    expect(res.errors?.length).toBeGreaterThan(0);
  });

  test("rejects a whitespace-only countryCode", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "somewhere",
          countryCode: "   ",
        },
      },
    });

    expect(res.data?.submitAddress).toBeFalsy();
    expect(res.errors?.[0]?.message).toMatch(/countryCode is required/i);
  });

  test("rejects an address missing streetAddress at the GraphQL level", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          countryCode: "DE",
        },
      },
    });

    // GraphQL's own input-coercion rejects this, since streetAddress is a required
    // (non-null) field on AddressInput — see the countryCode-missing test above.
    expect(res.data?.submitAddress).toBeFalsy();
    expect(res.errors?.length).toBeGreaterThan(0);
  });

  test("rejects a whitespace-only streetAddress", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "   ",
          locality: "Berlin",
          postalCode: "10115",
          countryCode: "DE",
        },
      },
    });

    expect(res.data?.submitAddress).toBeFalsy();
    expect(res.errors?.[0]?.message).toMatch(/streetAddress is required/i);
  });

  test("rejects a missing required field for the given country", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "Invalidenstraße 116",
          locality: "Berlin",
          countryCode: "DE",
          // missing postalCode, required for DE
        },
      },
    });

    expect(res.data?.submitAddress).toBeFalsy();
    expect(res.errors?.[0]?.message).toMatch(/postalCode/i);
  });

  test("rejects a postal code that doesn't match the country's format", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "Invalidenstraße 116",
          locality: "Berlin",
          postalCode: "ABCDE",
          countryCode: "DE",
        },
      },
    });

    expect(res.data?.submitAddress).toBeFalsy();

    expect(res.errors?.[0]?.message).toMatch(
      /Invalid postal code for country DE\. Example: \d{5}/,
    );
  });

  test("rejects a postal code that doesn't match the given US state", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "1 Infinite Loop",
          locality: "Cupertino",
          region: "CA",
          postalCode: "98014", // valid US zip, but not a California one
          countryCode: "US",
        },
      },
    });

    expect(res.data?.submitAddress).toBeFalsy();

    expect(res.errors?.[0]?.message).toMatch(
      /Invalid postal code for region CA in country US\. Example: \d{5}/,
    );
  });

  test("rejects an invalid region for the given country", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "1 Infinite Loop",
          locality: "Cupertino",
          region: "ZZ",
          postalCode: "95014",
          countryCode: "US",
        },
      },
    });

    expect(res.data?.submitAddress).toBeFalsy();
    expect(res.errors?.[0]?.message).toMatch(/region/i);
  });

  test("accepts a missing postal code where the country doesn't require one", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          // IE has a postal code format, but doesn't require one
          streetAddress: "1 Main Street",
          locality: "Dublin",
          countryCode: "IE",
        },
      },
    });

    expect(res.errors).toBeUndefined();
    expect(res.data?.submitAddress.countryCode).toBe("IE");
  });

  test("accepts any region where the country requires one but has no region list", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "1 Main Street",
          locality: "Charlotte Amalie",
          region: "St. Thomas",
          postalCode: "00802",
          countryCode: "VI",
        },
      },
    });

    expect(res.errors).toBeUndefined();
    expect(res.data?.submitAddress.region).toBe("St. Thomas");
  });

  test("resolves a region name to its code", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "1 Infinite Loop",
          locality: "Cupertino",
          region: "california",
          postalCode: "95014",
          countryCode: "US",
        },
      },
    });

    expect(res.errors).toBeUndefined();
    expect(res.data?.submitAddress.region).toBe("CA");
  });

  test("resolves a Latin region name in a country with non-Latin region names", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "1-1 Chiyoda",
          region: "Tokyo",
          postalCode: "100-0001",
          countryCode: "JP",
        },
      },
    });

    expect(res.errors).toBeUndefined();
    expect(res.data?.submitAddress.region).toBe("13");
  });

  test("rejects an unknown region where the region is optional but listed", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "1 Main Street",
          locality: "Dublin",
          region: "Atlantis",
          countryCode: "IE",
        },
      },
    });

    expect(res.data?.submitAddress).toBeFalsy();
    expect(res.errors?.[0]?.message).toMatch(/region/i);
  });

  test("rejects an unknown country code", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const { executor } = await makeAddressTestInstance(db, data.users[0].id);

    const res: any = await executor({
      document: parse(SUBMIT_ADDRESS),
      variables: {
        address: {
          streetAddress: "somewhere",
          countryCode: "ZZ",
        },
      },
    });

    expect(res.data?.submitAddress).toBeFalsy();
    expect(res.errors?.[0]?.message).toMatch(/country/i);
  });
});
