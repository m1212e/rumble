// The checks behind the built-in scalars and types (EmailAddress, PhoneNumber,
// PersonName, AddressInput). The engine registers those types itself; these
// exports run the same Rust code for values that do not arrive as GraphQL
// input, such as OIDC claims.
import * as wasm from "#wasm";
import { RumbleError } from "../error";
import type { AddressShape } from "./address";

export type { AddressShape } from "./address";

/** An address after `parseAddressInput`: trimmed, upper-cased codes, region as its code. */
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
 * Validates an email address and lowercases it, exactly as the `EmailAddress`
 * scalar does.
 */
export function normalizeEmailAddress(value: unknown): string {
  return check(() => wasm.scalarEmailAddress(value));
}

/**
 * Validates a phone number with real per-country rules and returns its E.164
 * form, as the `PhoneNumber` scalar does.
 */
export function normalizePhoneNumber(value: unknown): string {
  return check(() => wasm.scalarPhoneNumber(value));
}

/** Normalizes and validates a person's name, exactly as the `PersonName` scalar does. */
export function normalizePersonName(value: unknown): string {
  return check(() => wasm.scalarPersonName(value));
}

/**
 * Normalizes and validates an address with Google's libaddressinput metadata,
 * as `AddressInput` does. Throws one message listing every issue per field.
 */
export function parseAddressInput(
  value: AddressShape | unknown,
): NormalizedAddress {
  return check(() => wasm.scalarAddressInput(value));
}
