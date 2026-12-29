/**
 * What describes the values of a type: https://json-schema.org.
 *
 * @example
 * ```ts
 * { type: "string", pattern: "^[a-z-]+$" }
 * ```
 */
export type JsonSchema = {
  readonly type?:
    | "string"
    | "integer"
    | "number"
    | "boolean"
    | "array"
    | "object";
  readonly [keyword: string]: unknown;
};
