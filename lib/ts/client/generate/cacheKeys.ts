// The code that tells the cache how to find the key of an object.

import { type GraphQLNamedType, isObjectType } from "graphql";

/**
 * How the cache finds the key of objects it isn't just the `id` of: by the id
 * field of your choice, the primary key, or not at all, which keeps them with
 * the object they belong to.
 */
export function cacheKeys(
  types: GraphQLNamedType[],
  primaryKeys: Record<string, string[]>,
  idField?: string | boolean,
) {
  const keys: Record<string, string> = {};
  for (const type of types.filter(isObjectType)) {
    const has = (field: string) => field in type.getFields();
    const candidates = [
      typeof idField === "string" ? [idField] : [],
      primaryKeys[type.name] ?? [],
      ["id"],
      // urql takes it for an `id`
      ["_id"],
    ];

    const key = candidates.find((key) => key.length > 0 && key.every(has));
    if (!key) {
      keys[type.name] = "() => null";
    } else if (!["id", "_id"].includes(key.join())) {
      keys[type.name] = keyOf(key);
    }
  }

  return keys;
}

/**
 * Code that reads a key of these fields; none when one was not selected.
 */
function keyOf(fields: string[]) {
  if (fields.length === 1) {
    return `(data) => data.${fields[0]} as string | null`;
  }

  const values = fields.map((field) => `data.${field}`);
  const missing = values.map((value) => `${value} == null`).join(" || ");
  return `(data) => ${missing} ? null : JSON.stringify([${values.join(", ")}])`;
}
