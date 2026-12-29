import {
  type GraphQLArgument,
  GraphQLEnumType,
  type GraphQLInputField,
  GraphQLInputObjectType,
  GraphQLNonNull,
  GraphQLObjectType,
  GraphQLScalarType,
  type GraphQLType,
  getNamedType,
  isListType,
  isRequiredArgument,
} from "graphql";
import type { JsonSchema } from "../../types/jsonSchema";

/**
 * The TypeScript types of the scalars' values. Dates are `Date`s on the
 * client, and rumble's own string scalars are plain strings on the wire.
 */
const SCALARS: Record<string, string> = {
  ID: "string",
  String: "string",
  Boolean: "boolean",
  Int: "number",
  Float: "number",
  BigInt: "number | bigint",
  Decimal: "string",
  Date: "Date",
  DateTime: "Date",
  JSON: "any",
  EmailAddress: "string",
  PersonName: "string",
  PhoneNumber: "string",
};

/**
 * What arguments of a scalar take besides its values.
 */
const ALSO_TAKEN: Record<string, string> = {
  BigInt: "BigInt | bigint",
  Decimal: "Decimal | number",
};

/**
 * The TypeScript type of a named GraphQL type: the scalars and enums by their
 * values, objects by their fields. Fields to select from, or with arguments,
 * are functions.
 */
export function makeTSRepresentation(type: unknown): string {
  if (type instanceof GraphQLScalarType) {
    return SCALARS[type.name] ?? typeOfJson(jsonSchemaOf(type));
  }

  if (type instanceof GraphQLEnumType) {
    return type
      .getValues()
      .map((value) => `"${value.name}"`)
      .join(" | ");
  }

  if (type instanceof GraphQLInputObjectType) {
    return block(Object.values(type.getFields()).map(inputField));
  }

  if (type instanceof GraphQLObjectType) {
    return block(
      Object.values(type.getFields()).map((field) => {
        const result = reference(field.type);
        const args = field.args.length > 0 ? argsOf(field.args) : "";
        const isFunction =
          args || getNamedType(field.type) instanceof GraphQLObjectType;

        return `${doc(field)}${field.name}: ${isFunction ? `(${args}) => ${result}` : result}`;
      }),
    );
  }

  throw new Error(`Unknown model type: ${type}`);
}

const JSON_SCHEMA_URL = "data:application/schema+json,";

/**
 * What a scalar's values look like. rumble writes it into the URL that
 * specifies the scalar; other URLs lead to documentation.
 */
function jsonSchemaOf({ specifiedByURL: url }: GraphQLScalarType): JsonSchema {
  return url?.startsWith(JSON_SCHEMA_URL)
    ? JSON.parse(decodeURIComponent(url.slice(JSON_SCHEMA_URL.length)))
    : {};
}

/**
 * The TypeScript type of what a JSON Schema describes. Objects are `unknown`:
 * the client takes an object type for one whose fields are selected.
 */
function typeOfJson({ type, enum: values, items = {} }: JsonSchema): string {
  if (Array.isArray(values)) {
    return values.map((value) => JSON.stringify(value)).join(" | ");
  }

  switch (type) {
    case "string":
    case "boolean":
    case "number":
      return type;
    case "integer":
      return "number";
    case "array":
      return `(${typeOfJson(items as JsonSchema)})[]`;
    default:
      return "unknown";
  }
}

function argsOf(args: readonly GraphQLArgument[]) {
  const optional = args.some(isRequiredArgument) ? "" : "?";
  return `p${optional}: ${block(args.map(inputField))}`;
}

/**
 * An argument or a field of an input type; it can be left out unless the API
 * requires it.
 */
function inputField(field: GraphQLArgument | GraphQLInputField) {
  // the same rule for both
  const required = isRequiredArgument(field as GraphQLArgument);
  const type = reference(field.type, true);
  return `${doc(field)}${field.name}${required ? "" : "?"}: ${type}${required ? "" : " | undefined"}`;
}

/**
 * A type by its name, with its lists and nulls: `[Int]!` is
 * `(Int | null)[]`.
 */
function reference(type: GraphQLType, input = false): string {
  if (!(type instanceof GraphQLNonNull)) {
    return `${reference(new GraphQLNonNull(type), input)} | null`;
  }

  const inner = type.ofType;
  if (isListType(inner)) {
    const item = reference(inner.ofType, input);
    return item.includes("|") ? `(${item})[]` : `${item}[]`;
  }

  return (input && ALSO_TAKEN[inner.name]) || inner.name;
}

/**
 * The description from the schema as a comment, which editors show.
 */
export function doc({
  description,
  deprecationReason,
}: {
  description?: string | null;
  deprecationReason?: string | null;
}) {
  const lines = (description ?? "").split("\n").filter(Boolean);
  if (deprecationReason) {
    lines.push(`@deprecated ${deprecationReason}`);
  }

  return lines.length > 0
    ? `/**\n${lines.map((line) => ` * ${line.replaceAll("*/", "*\\/")}`).join("\n")}\n */\n`
    : "";
}

function block(lines: string[]) {
  return `{\n${lines.join(",\n").replace(/^/gm, "  ")}\n}`;
}
