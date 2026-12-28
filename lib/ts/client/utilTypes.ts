import type { argsKey } from "./operation";

/**
 * The `__args` a selection of a field takes, from the parameter `P` of the field's generated
 * function: none for a field without arguments (`() => X` infers `unknown`), optional when every
 * argument is optional (`(p?: A) => X` infers `A | undefined`), required otherwise. Checking
 * `P extends Record<string, any>` alone misses the optional case, whose `undefined` fails it, and
 * then leaves `__args` unchecked.
 */
export type ArgsSelection<P> = unknown extends P
  ? unknown
  : undefined extends P
    ? { [argsKey]?: NonNullable<P> }
    : { [argsKey]: P };

/**
 * The type inside any lists and nulls.
 */
export type Unwrapped<T> = unknown extends T
  ? T
  : NonNullable<T> extends readonly (infer Item)[]
    ? Unwrapped<Item>
    : NonNullable<T>;

/**
 * Whether a field answers objects, whose fields are selected. Dates, JSON
 * (`any`) and scalars that don't say what they are (`unknown`) are values.
 */
export type IsSelectable<T> =
  unknown extends Unwrapped<T>
    ? false
    : Unwrapped<T> extends Date
      ? false
      : Unwrapped<T> extends object
        ? true
        : false;

export type RequireAtLeastOneFieldSet<T> = {
  [K in keyof T]: Required<Pick<T, K>> & Partial<Omit<T, K>>;
}[keyof T];
