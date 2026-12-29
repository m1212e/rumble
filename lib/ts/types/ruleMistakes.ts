// Finds in the type of a rule's answer what lost its condition on the way.
// rumble refuses the same at runtime; here it shows while you write it.

import type { Filter } from "#wasm";
import type { FieldsOf } from "./schema";

/**
 * An argument that nobody can pass, with the mistake as its type, when `Answer`
 * has one. `Any` is the type of all answers, which is what TypeScript tries
 * before it knows more.
 */
export type NoMistake<DB, T extends string, Answer, Any> = [Any] extends [
  Answer,
]
  ? []
  : [MistakeIn<DB, T, Awaited<Answer>>] extends [never]
    ? []
    : [mistake: MistakeIn<DB, T, Awaited<Answer>>];

type MistakeIn<DB, T extends string, Answer> = Answer extends
  | undefined
  | null
  | string
  | Filter
  ? never
  :
      | Lost<Answer>
      | UnknownKey<Answer, "where" | "columns" | "limit">
      | (Answer extends { where: infer Condition extends object }
          ? Condition extends Whole
            ? never
            : UnknownKey<
                Condition,
                keyof FieldsOf<DB, T> | "AND" | "OR" | "NOT" | "RAW"
              >
          : never);

/**
 * Values that are not looked into.
 */
type Whole =
  | Filter
  | Date
  | Uint8Array
  | ((...args: any[]) => unknown)
  | string
  | number
  | boolean
  | bigint
  | symbol
  | null;

/**
 * Values that may be undefined, and objects that may be empty. `any` can't be
 * looked into.
 */
type Lost<T> = 0 extends 1 & T
  ? never
  : T extends undefined
    ? "a value may be undefined"
    : T extends Whole
      ? never
      : T extends readonly (infer Item)[]
        ? Lost<Item>
        : [keyof T] extends [never]
          ? "an object may be empty"
          : IsDeclared<T> extends true
            ? never
            : {
                // a key that is only ever undefined comes from `a ? { key } : {}`
                [Key in keyof T]-?: [Required<T>[Key]] extends [never]
                  ? "an object may be empty"
                  : Lost<Required<T>[Key]>;
              }[keyof T];

/**
 * Whether it is a type of Drizzle, not that of a filter written out: it has
 * all the keys there are, and refers to itself.
 */
type IsDeclared<T> = "RAW" extends keyof T
  ? true
  : "arrayOverlaps" extends keyof T
    ? true
    : false;

type UnknownKey<T, Known extends PropertyKey> =
  Exclude<keyof T, Known> extends infer Key extends string
    ? `unknown key "${Key}"`
    : never;
