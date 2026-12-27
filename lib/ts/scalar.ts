// Scalars, stated once and used as the types of Drizzle columns, arguments and
// fields. They exist before `rumble()` does, as the Drizzle schema needs them.

import { customType } from "drizzle-orm/pg-core";
import {
  normalizeEmailAddress,
  normalizePersonName,
  normalizePhoneNumber,
} from "#wasm";
import type { MakeScalar, Scalar, ScalarColumn } from "./types/graphql";

/**
 * Drizzle's builder of a column with the type `scalar`: rumble's own by name,
 * one of the app's as `scalar()` made it. `check` runs on every value on its
 * way to the database.
 */
function columnOf<T>(
  scalar: string | Scalar<string, T>,
  check: (value: T) => T,
): ScalarColumn<T> {
  const params = {
    dataType: (config?: { sqlType?: string }) => config?.sqlType ?? "text",
    toDriver: check,
    // drizzle keeps it for `scalarOf`
    scalar,
  };

  return customType<any>(params) as unknown as ScalarColumn<T>;
}

/**
 * The scalar a Drizzle column was made with.
 */
export function scalarOf(
  column: any,
): string | Scalar<string, unknown> | undefined {
  return column.config?.customTypeParams?.scalar;
}

/**
 * Makes a scalar of your own. Use it as the type of arguments and fields, and
 * its `column` in your Drizzle schema. `parse` checks what clients send and
 * sets the TypeScript type your code sees; throw a `RumbleError` to reject a
 * value. `serialize` turns a value into what clients get, if that differs.
 *
 * @example
 * ```ts
 * export const Slug = scalar("Slug", {
 *   parse: (v) => String(v).trim().toLowerCase().replaceAll(" ", "-"),
 * });
 *
 * // the Drizzle schema: filters and writes of the column are checked, too
 * export const posts = pgTable("posts", { slug: Slug.column().notNull() });
 *
 * // arguments and fields
 * r.queryField("free", { type: "Boolean", args: { slug: Slug }, resolve });
 * ```
 */
export const scalar: MakeScalar = (name: string, config: any): any => {
  const { description, parse, serialize, jsonSchema } = config;
  const made: any = { name, description, parse, serialize, jsonSchema };

  // a value is fine if a client could have sent it
  made.column = columnOf(made, (value) =>
    parse(serialize ? serialize(value) : value),
  );

  return made;
};

/**
 * A text column of email addresses: the `EmailAddress` scalar in the API.
 * Filters and writes check and normalize their values, also those of your own
 * Drizzle queries. What the database holds is read as it is.
 *
 * @example
 * ```ts
 * export const users = pgTable("users", { email: emailAddress().notNull() });
 * ```
 */
export const emailAddress = columnOf<string>(
  "EmailAddress",
  normalizeEmailAddress,
);

/**
 * Like `emailAddress`, for the `PhoneNumber` scalar.
 */
export const phoneNumber = columnOf<string>(
  "PhoneNumber",
  normalizePhoneNumber,
);

/**
 * Like `emailAddress`, for the `PersonName` scalar.
 */
export const personName = columnOf<string>("PersonName", normalizePersonName);
