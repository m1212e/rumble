// The scalars and types every rumble schema has besides its models.
import { parsePhoneNumberFromString } from "libphonenumber-js";
import { RumbleError } from "../error";
import { parseAddressInput } from "./addressValidation";

export type { AddressShape } from "./address";
export { parseAddressInput } from "./addressValidation";

// the HTML living standard's definition, as graphql-scalars checks it
const EMAIL =
  /^[a-zA-Z0-9.!#$%&'*+/=?^_`{|}~-]+@[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(?:\.[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*$/;

/**
 * Validates an email address and lowercases it, exactly as the `EmailAddress`
 * scalar does. For values that do not arrive as GraphQL input, such as OIDC claims.
 */
export function normalizeEmailAddress(value: unknown): string {
  if (typeof value !== "string")
    throw new RumbleError(`Email address is not a string: ${value}`);
  if (!EMAIL.test(value))
    throw new RumbleError(`Invalid email address: ${value}`);
  return value.toLowerCase();
}

/**
 * Validates a phone number with libphonenumber-js (real per-country rules,
 * not just the E.164 shape) and returns its E.164 form, as the `PhoneNumber`
 * scalar does.
 */
export function normalizePhoneNumber(value: unknown): string {
  if (typeof value !== "string")
    throw new RumbleError(`Phone number value is not a string: ${value}`);
  const phone = parsePhoneNumberFromString(value);
  if (!phone?.isValid()) {
    throw new RumbleError(
      `Invalid phone number: ${value}. Please provide a valid phone number including its country calling code, e.g. +4915123456789.`,
    );
  }
  return phone.number;
}

const MAX_NAME_LENGTH = 200;
const NAME = /^[\p{L}\p{M}]+(?:(?:[ '-]|\.\x20?)[\p{L}\p{M}]+)*\.?$/u;
// smart punctuation on phones and word processors swaps these in for ' and -
const APOSTROPHE_VARIANTS = /[‘’ʼ´`]/gu;
const HYPHEN_VARIANTS = /[‐-―−]/gu;

/** Normalizes and validates a person's name, exactly as the `PersonName` scalar does. */
export function normalizePersonName(value: unknown): string {
  if (typeof value !== "string")
    throw new RumbleError(`Name value is not a string: ${value}`);
  const normalized = value
    .normalize("NFC")
    .replace(/[\p{Cc}\p{Cf}]/gu, "")
    .replace(APOSTROPHE_VARIANTS, "'")
    .replace(HYPHEN_VARIANTS, "-")
    .replace(/\p{Zs}+/gu, " ")
    .trim()
    .replace(/ ?- ?/gu, "-")
    .replace(/([-'])\1+/gu, "$1")
    .replace(/^[-']+|[-']+$/gu, "")
    .trim();
  if (normalized.length === 0) throw new RumbleError("Name must not be empty.");
  if (normalized.length > MAX_NAME_LENGTH) {
    throw new RumbleError(
      `Name must not be longer than ${MAX_NAME_LENGTH} characters.`,
    );
  }
  if (!NAME.test(normalized)) {
    throw new RumbleError(
      `Invalid name: ${value}. Names may only contain letters and the separators space, apostrophe, hyphen and period, and may not start with or repeat a separator.`,
    );
  }
  return normalized;
}

type Builder = {
  scalar(
    name: string,
    description: string | undefined,
    parse: unknown,
    serialize: unknown,
  ): void;
  inputType(
    name: string,
    description: string | undefined,
    fields: string[][],
    validate: unknown,
  ): void;
  objectType(
    name: string,
    description: string | undefined,
    fields: string[][],
  ): void;
};

const ADDRESS_FIELDS = [
  "streetAddress",
  "locality",
  "region",
  "postalCode",
  "countryCode",
];

/** Registers the built-in scalars and types. */
export function registerBuiltInTypes(builder: Builder) {
  builder.scalar(
    "EmailAddress",
    "An email address as the HTML standard defines it (https://html.spec.whatwg.org/multipage/input.html#valid-e-mail-address). Lowercased.",
    normalizeEmailAddress,
    normalizeEmailAddress,
  );
  builder.scalar(
    "PhoneNumber",
    "A phone number, validated with real per-country rules and sent as E.164 (https://en.wikipedia.org/wiki/E.164), e.g. +4915123456789. The country calling code is required.",
    normalizePhoneNumber,
    normalizePhoneNumber,
  );
  builder.scalar(
    "PersonName",
    "A person's name. Unicode letters from any script, with space, apostrophe, hyphen and period between name parts. NFC normalized, invisible characters stripped, whitespace collapsed, typographic apostrophes and dashes corrected.",
    normalizePersonName,
    normalizePersonName,
  );
  builder.objectType(
    "Address",
    "A postal address, modeled after the OIDC `address` claim and schema.org's PostalAddress.",
    ADDRESS_FIELDS.map((f) => [f, "String"]),
  );
  builder.inputType(
    "AddressInput",
    "Input counterpart of Address, validated and normalized with Google's libaddressinput metadata (offline). countryCode and streetAddress are required, the other fields depend on the country.",
    ADDRESS_FIELDS.map((f) => [
      f,
      f === "countryCode" || f === "streetAddress" ? "String!" : "String",
    ]),
    parseAddressInput,
  );
}
