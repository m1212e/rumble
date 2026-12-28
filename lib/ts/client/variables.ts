// Turns the arguments of a request into the JSON of its variables.

import type {
  IntrospectionInputObjectType,
  IntrospectionTypeRef,
} from "graphql";
import { nameOf, type Types } from "./schemaTypes";

/**
 * `undefined` means "not given", so it is left out like a missing key. Only an
 * explicit `null` is sent, which resolvers may tell apart (clear a value or
 * keep it).
 */
export function givenEntries(values: object): [string, any][] {
  return Object.entries(values).filter(([, value]) => value !== undefined);
}

/**
 * An argument as JSON: dates as the text of their scalar, bigints as numbers,
 * or as text where a number would round them.
 */
export function toVariable(
  value: any,
  type: IntrospectionTypeRef,
  types: Types,
): unknown {
  // list items get here undefined, and a list has no way to leave one out
  if (value === undefined || value === null) {
    return null;
  }

  if (Array.isArray(value)) {
    return value.map((item) => toVariable(item, type, types));
  }

  const name = nameOf(type);
  const input = types.get(name);
  if (
    typeof value === "object" &&
    !(value instanceof Date) &&
    input?.kind === "INPUT_OBJECT"
  ) {
    return toInputObject(value, input, types);
  }

  return toScalar(value, name);
}

function toScalar(value: any, name: string): unknown {
  if (value instanceof Date) {
    return dateToText(value, name);
  }

  if (typeof value === "bigint") {
    const number = Number(value);
    return Number.isSafeInteger(number) ? number : String(value);
  }

  if (typeof value === "symbol" || typeof value === "function") {
    throw new Error(`Cannot stringify a ${typeof value} to send as gql arg`);
  }

  return value;
}

function toInputObject(
  value: object,
  { name, inputFields }: IntrospectionInputObjectType,
  types: Types,
): object {
  const entries = givenEntries(value).map(([key, item]): [string, unknown] => {
    const field = inputFields.find((f) => f.name === key);
    if (!field) {
      const known = inputFields.map((f) => f.name).join(", ");
      throw new Error(`${name} has no field ${key}, only ${known}`);
    }

    return [key, toVariable(item, field.type, types)];
  });

  return inputFields.some((f) => f.name === thenKey)
    ? inOrder(entries)
    : Object.fromEntries(entries);
}

/**
 * The field of an `orderBy` with what to sort by next.
 */
const thenKey = "THEN";

/**
 * An `orderBy` with one key per level: urql sorts the keys of an object before
 * it sends them, and takes two requests for one that differ in their order only.
 */
function inOrder(entries: [string, unknown][]): object {
  const next = entries.find(([key]) => key === thenKey)?.[1];
  const levels: object[] = entries
    .filter(([key]) => key !== thenKey)
    .map(([key, direction]) => ({ [key]: direction }));

  if (next) {
    levels.push(next);
  }

  return levels.length > 0
    ? levels.reduceRight((then, level) => ({ ...level, [thenKey]: then }))
    : {};
}

function dateToText(date: Date, scalar: string): string {
  if (scalar !== "Date" && scalar !== "DateTime") {
    throw new Error(
      `Unrecognized date type ${scalar}, expected Date or DateTime`,
    );
  }

  const iso = date.toISOString();
  return scalar === "Date" ? iso.slice(0, 10) : iso;
}
