import { describe, expect, test } from "bun:test";
import { parseAddressInput, RumbleError } from "../lib/ts";

const californiaAddress = {
  streetAddress: "1 Infinite Loop",
  locality: "Cupertino",
  region: "california",
  postalCode: "95014",
  countryCode: "us",
};

describe("address validation exports", () => {
  test("normalizes region names and country codes", () => {
    const address = parseAddressInput(californiaAddress);

    expect(address.region).toBe("CA");
    expect(address.countryCode).toBe("US");
  });

  test("reports unknown countries", () => {
    expect(() =>
      parseAddressInput({ streetAddress: "somewhere", countryCode: "ZZ" }),
    ).toThrow("countryCode: Unknown country code: ZZ");
  });

  test("resolves region names and rejects unknown ones", () => {
    expect(
      parseAddressInput({
        ...californiaAddress,
        region: "New York",
        postalCode: "10001",
      }).region,
    ).toBe("NY");

    expect(() =>
      parseAddressInput({ ...californiaAddress, region: "Atlantis" }),
    ).toThrow(/^region: /);
  });

  test("reports issues per field as RumbleError", () => {
    expect(() =>
      parseAddressInput({ ...californiaAddress, postalCode: "X" }),
    ).toThrow(/^postalCode: /);

    expect(() =>
      parseAddressInput({ ...californiaAddress, postalCode: "X" }),
    ).toThrow(RumbleError);
  });
});
