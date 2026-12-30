// Looks up the types of the schema the generated client ships.

import { isEqual } from "es-toolkit";
import type {
  IntrospectionQuery,
  IntrospectionType,
  IntrospectionTypeRef,
} from "graphql";

/**
 * The types of a schema by name.
 */
export type Types = Map<string, IntrospectionType>;

const typesOfSchema = new WeakMap<IntrospectionQuery, Types>();

export function typesOf(schema: IntrospectionQuery): Types {
  let types = typesOfSchema.get(schema);
  if (!types) {
    types = new Map(schema.__schema.types.map((type) => [type.name, type]));
    typesOfSchema.set(schema, types);
  }

  return types;
}

/**
 * The field `name` of the queries or subscriptions.
 */
function rootField(
  schema: IntrospectionQuery,
  root: "queryType" | "subscriptionType",
  name: string,
) {
  const rootType = schema.__schema[root];
  const type = rootType && typesOf(schema).get(rootType.name);
  return type?.kind === "OBJECT"
    ? type.fields.find((field) => field.name === name)
    : undefined;
}

/**
 * Whether the subscription field `name` answers an object, or a list of them,
 * that may be null.
 */
export function isNullableObject(
  schema: IntrospectionQuery,
  name: string,
): boolean {
  const type = rootField(schema, "subscriptionType", name)?.type;
  return (
    !!type &&
    type.kind !== "NON_NULL" &&
    typesOf(schema).get(nameOf(type))?.kind === "OBJECT"
  );
}

/**
 * Whether the subscription field `name` is the twin rumble gives to the query of
 * that name, and no field of the app's own.
 */
export function isTwinOfQuery(
  schema: IntrospectionQuery,
  name: string,
): boolean {
  const [query, subscription] = (
    ["queryType", "subscriptionType"] as const
  ).map((root) => {
    const field = rootField(schema, root, name);
    return field && { type: field.type, args: field.args };
  });

  return !!query && isEqual(query, subscription);
}

export function typeToString(type: IntrospectionTypeRef): string {
  if (type.kind === "NON_NULL") {
    return `${typeToString(type.ofType)}!`;
  }

  return type.kind === "LIST" ? `[${typeToString(type.ofType)}]` : type.name;
}

/**
 * The name of the type inside any NON_NULL and LIST wrappers.
 */
export function nameOf(type: IntrospectionTypeRef): string {
  // named types may carry an `ofType: null`
  const { ofType, name } = type as {
    ofType?: IntrospectionTypeRef | null;
    name: string;
  };

  return ofType ? nameOf(ofType) : name;
}
