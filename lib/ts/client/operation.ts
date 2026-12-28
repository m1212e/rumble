// Writes the GraphQL text and variables of a request, and reads the dates in
// its answer. Both follow the schema the generated client ships.

import { capitalize, isEqual } from "es-toolkit";
import type {
  IntrospectionField,
  IntrospectionInputObjectType,
  IntrospectionInputValue,
  IntrospectionQuery,
  IntrospectionType,
  IntrospectionTypeRef,
} from "graphql";

/**
 * The key of a field's arguments in a selection.
 */
export const argsKey = "__args";

type Selection = Record<string, any>;

type Types = Map<string, IntrospectionType>;

/**
 * Turns a value of the answer into what the client hands out.
 */
type Read = (value: any) => any;

const typesOfSchema = new WeakMap<IntrospectionQuery, Types>();

function typesOf(schema: IntrospectionQuery): Types {
  let types = typesOfSchema.get(schema);
  if (!types) {
    types = new Map(schema.__schema.types.map((type) => [type.name, type]));
    typesOfSchema.set(schema, types);
  }

  return types;
}

/**
 * Whether the subscription field `name` is the twin rumble gives to the query of
 * that name, and no field of the app's own.
 */
export function isTwinOfQuery(
  schema: IntrospectionQuery,
  name: string,
): boolean {
  const { queryType, subscriptionType } = schema.__schema;
  const [query, subscription] = [queryType, subscriptionType].map((root) => {
    const type = root && typesOf(schema).get(root.name);
    const field =
      type?.kind === "OBJECT" && type.fields.find((f) => f.name === name);
    return field && { type: field.type, args: field.args };
  });

  return !!query && isEqual(query, subscription);
}

function typeToString(type: IntrospectionTypeRef): string {
  if (type.kind === "NON_NULL") {
    return `${typeToString(type.ofType)}!`;
  }

  return type.kind === "LIST" ? `[${typeToString(type.ofType)}]` : type.name;
}

/**
 * The name of the type inside any NON_NULL and LIST wrappers.
 */
function nameOf(type: IntrospectionTypeRef): string {
  // named types may carry an `ofType: null`
  const { ofType, name } = type as {
    ofType?: IntrospectionTypeRef | null;
    name: string;
  };

  return ofType ? nameOf(ofType) : name;
}

/**
 * `undefined` means "not given", so it is left out like a missing key. Only an
 * explicit `null` is sent, which resolvers may tell apart (clear a value or
 * keep it).
 */
function givenEntries(values: object): [string, any][] {
  return Object.entries(values).filter(([, value]) => value !== undefined);
}

/**
 * An argument as JSON: dates as the text of their scalar, bigints as numbers,
 * or as text where a number would round them.
 */
function toVariable(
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

/**
 * Applies `read` to the items of a list, however deep, or to a single value.
 */
function eachItem(read: Read): Read {
  const each: Read = (value) =>
    Array.isArray(value) ? value.map(each) : value && read(value);

  return each;
}

const toDate: Read = (value) => new Date(value);

/**
 * How to read the scalars that JSON has another form for. The API sends a
 * `BigInt` as text when a number would be rounded.
 */
const READERS: Record<string, Read> = {
  Date: toDate,
  DateTime: toDate,
  BigInt: (value) => (typeof value === "string" ? BigInt(value) : value),
};

/**
 * Reads some fields of a row, or of the rows of a list.
 */
function readFields(readers: [string, Read][]): Read | undefined {
  if (readers.length === 0) {
    return undefined;
  }

  return eachItem((row) => {
    // a copy: the row may belong to urql's cache
    const copy = { ...row };
    for (const [key, read] of readers) {
      copy[key] = read(copy[key]);
    }

    return copy;
  });
}

/**
 * The fields to ask for, with the id field where the type has one, at every
 * depth. The caller's selection, which is often shared, stays as it is.
 */
function selectedFields(
  selection: Selection,
  fields: readonly IntrospectionField[],
  idField?: string,
): [string, any][] {
  const selected = Object.entries(selection).filter(
    ([key, value]) => key !== argsKey && value,
  );

  const addsId =
    idField &&
    selection[idField] === undefined &&
    fields.some((f) => f.name === idField);

  return addsId ? [[idField, true], ...selected] : selected;
}

/**
 * Builds the operation for one root field. `read` turns the field's answer
 * into the result, with a `Date` or a `bigint` for what JSON can't hold.
 */
export function makeOperation({
  operationVerb,
  queryName,
  schema,
  input,
  autoIncludeIdField,
}: {
  operationVerb: "query" | "subscription" | "mutation";
  queryName: string;
  schema: IntrospectionQuery;
  input?: Selection;
  autoIncludeIdField?: string;
}): { operationString: string; variables: Record<string, any>; read: Read } {
  const types = typesOf(schema);
  const variables: Record<string, any> = {};
  const declarations: string[] = [];

  /**
   * Declares a variable for an argument, numbered when its name is taken.
   */
  const variable = (value: unknown, arg: IntrospectionInputValue) => {
    let name = arg.name;
    for (let i = 1; name in variables; i++) {
      name = `${arg.name}${i}`;
    }

    variables[name] = toVariable(value, arg.type, types);
    declarations.push(`$${name}: ${typeToString(arg.type)}`);
    return `${arg.name}: $${name}`;
  };

  const writeArgs = (field: IntrospectionField, args: object = {}) => {
    const written = givenEntries(args).map(([key, value]) => {
      const arg = field.args.find((a) => a.name === key);
      if (!arg) {
        throw new Error(
          `Argument ${key} not found in field args list ${JSON.stringify(field.args.map((a) => a.name))}`,
        );
      }

      return variable(value, arg);
    });

    return written.length > 0 ? `(${written.join(", ")})` : "";
  };

  /**
   * The text of a field, and how to read its answer if JSON has another form for it.
   */
  const writeField = (
    field: IntrospectionField,
    selection?: Selection,
  ): { text: string; read?: Read } => {
    const text = field.name + writeArgs(field, selection?.[argsKey]);
    const name = nameOf(field.type);
    if (READERS[name]) {
      return { text, read: eachItem(READERS[name]) };
    }

    const type = types.get(name);
    if (!selection || (type?.kind !== "OBJECT" && type?.kind !== "INTERFACE")) {
      return { text };
    }

    const readers: [string, Read][] = [];
    const lines = selectedFields(
      selection,
      type.fields,
      autoIncludeIdField,
    ).map(([key, value]) => {
      const child = type.fields.find((f) => f.name === key);
      if (!child) {
        // `__typename`; the API refuses other names
        return key;
      }

      const written = writeField(
        child,
        typeof value === "object" ? value : undefined,
      );

      if (written.read) {
        readers.push([key, written.read]);
      }

      return written.text;
    });

    return {
      text: `${text} {\n${lines.join("\n")}\n}`,
      read: readFields(readers),
    };
  };

  const root = types.get(schema.__schema[`${operationVerb}Type`]?.name ?? "");
  const field =
    root?.kind === "OBJECT" && root.fields.find((f) => f.name === queryName);

  if (!field) {
    throw new Error(`The API has no ${operationVerb} ${queryName}`);
  }

  const { text, read = (value) => value } = writeField(field, input);

  const declared = declarations.length ? `(${declarations.join(", ")})` : "";
  const name = `${capitalize(queryName)}${capitalize(operationVerb)}`;

  return {
    operationString: `${operationVerb} ${name}${declared} { ${text} }`,
    variables,
    read,
  };
}
