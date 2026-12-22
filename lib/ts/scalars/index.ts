// The checks behind the built-in scalars and types (EmailAddress, PhoneNumber,
// PersonName, AddressInput). The engine registers those types itself; these
// exports run the same Rust code for values that do not arrive as GraphQL
// input, such as OIDC claims.
import * as wasm from "#wasm";
import { RumbleError } from "../error";
import type { AddressShape } from "./address";

export type { AddressShape } from "./address";

/** An address as `parseAddressInput` returns it. */
export type NormalizedAddress = {
  streetAddress: string | null;
  locality: string | null;
  region: string | null;
  postalCode: string | null;
  countryCode: string;
};

function check<T>(run: () => T): T {
  try {
    return run();
  } catch (e) {
    throw new RumbleError(e instanceof Error ? e.message : String(e));
  }
}

/**
 * Normalizes an email address the way the `EmailAddress` scalar does. Use it
 * for values that don't come in through the API, like OIDC claims. Throws a
 * `RumbleError` when the address is invalid.
 *
 * @example
 * ```ts
 * const email = normalizeEmailAddress(claims.email);
 * ```
 */
export function normalizeEmailAddress(value: unknown): string {
  return check(() => wasm.scalarEmailAddress(value));
}

/**
 * Normalizes a phone number the way the `PhoneNumber` scalar does. Throws a
 * `RumbleError` when the number is invalid.
 */
export function normalizePhoneNumber(value: unknown): string {
  return check(() => wasm.scalarPhoneNumber(value));
}

/**
 * Normalizes a person's name the way the `PersonName` scalar does. Throws a
 * `RumbleError` when the name is invalid.
 */
export function normalizePersonName(value: unknown): string {
  return check(() => wasm.scalarPersonName(value));
}

/**
 * Normalizes a postal address the way the `AddressInput` type does. Throws a
 * `RumbleError` naming every invalid field.
 */
export function parseAddressInput(
  value: AddressShape | unknown,
): NormalizedAddress {
  return check(() => wasm.scalarAddressInput(value));
}
