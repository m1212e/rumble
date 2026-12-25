// GraphQL types as you write them, like `{ type: "Int", nullable: true }`, the
// TypeScript types of their values, and the functions that add your own.

import type { NormalizedAddress } from "#wasm";

/**
 * The scalars every rumble schema has, as arguments arrive.
 */
type Scalars = {
  String: string;
  ID: string;
  Int: number;
  Float: number;
  BigInt: number;
  Boolean: boolean;
  DateTime: string;
  Date: string;
  JSON: unknown;
  EmailAddress: string;
  PhoneNumber: string;
  PersonName: string;
  Address: NormalizedAddress;
  AddressInput: NormalizedAddress;
};

/**
 * What resolvers may return for the scalars: also the values rows have.
 */
export type OutputScalars = Omit<
  Scalars,
  "ID" | "BigInt" | "DateTime" | "Date"
> & {
  ID: string | number | bigint;
  BigInt: number | bigint;
  DateTime: string | Date;
  Date: string | Date;
};

declare const valueType: unique symbol;
declare const typeKind: unique symbol;

export type TypeKind = "input" | "output";

/**
 * A type you defined, e.g. with `r.scalar`. Use it as a `type`.
 *
 * @example
 * ```ts
 * const Cents = r.scalar("Cents", { parse: (v) => Number(v) });
 * r.queryField("price", { type: Cents, resolve: () => 1999 });
 * ```
 */
export type TypeRef<
  N extends string,
  T,
  Kind extends TypeKind = TypeKind,
> = N & {
  readonly [valueType]: T;
  // a parameter, so a ref fits where each kind it has is asked for
  readonly [typeKind]: (kind: Kind) => void;
};

/**
 * A GraphQL type. Type `"` to see the available types.
 *
 * @example
 * ```ts
 * r.queryField("tags", { type: ["String"], resolve: () => ["a"] });
 * ```
 */
export type TypeSpec<Kind extends TypeKind> =
  keyof Scalars | TypeRef<string, unknown, Kind> | readonly [TypeDef<Kind>];

export type TypeOptions = {
  /**
   * Allows `null`. A nullable argument or input field may be left out.
   *
   * @default false
   */
  nullable?: boolean;

  /**
   * Describes it in the schema, e.g. in GraphiQL.
   */
  description?: string;
};

/**
 * A type, or a type with options like `{ type: "Int", nullable: true }`.
 */
export type TypeDef<Kind extends TypeKind> =
  | TypeSpec<Kind>
  | ({
      /**
       * The GraphQL type. Type `"` to see the available types.
       */
      type: TypeSpec<Kind>;
    } & TypeOptions);

/**
 * The arguments of a field, or the fields of an input or object type.
 */
export type TypeDefs<Kind extends TypeKind> = Record<string, TypeDef<Kind>>;

/**
 * `Defs` as written, with unknown options like `nullabe` as errors: inferred
 * generics accept any key.
 */
export type ExactDefs<Defs> = { [K in keyof Defs]: ExactDef<Defs[K]> };

type ExactDef<Def> = Def extends readonly [infer Item]
  ? readonly [ExactDef<Item>]
  : Def extends { type: infer Spec }
    ? { type: ExactDef<Spec> } & TypeOptions & {
          [K in Exclude<keyof Def, "type" | keyof TypeOptions>]: never;
        }
    : Def;

/**
 * The TypeScript type of a type's values, e.g. `["Int"]` -> `number[]`.
 */
export type ValueOf<Def, Builtin = Scalars> = Def extends {
  type: infer Spec;
  nullable: true;
}
  ? ValueOf<Spec, Builtin> | null | undefined
  : Def extends { type: infer Spec }
    ? ValueOf<Spec, Builtin>
    : Def extends { readonly [valueType]: infer T }
      ? T
      : Def extends keyof Builtin
        ? Builtin[Def]
        : Def extends readonly [infer Item]
          ? ValueOf<Item, Builtin>[]
          : unknown;

type NullableKeys<Defs> = {
  [K in keyof Defs]: Defs[K] extends { nullable: true } ? K : never;
}[keyof Defs];

type Simplify<T> = { [K in keyof T]: T[K] } & {};

/**
 * The values of a field's arguments, or of an input type's fields.
 */
export type ArgsOf<Defs, Builtin = Scalars> = Simplify<
  {
    readonly [K in Exclude<keyof Defs, NullableKeys<Defs>>]: ValueOf<
      Defs[K],
      Builtin
    >;
  } & {
    readonly [K in NullableKeys<Defs>]?: ValueOf<Defs[K], Builtin>;
  }
>;

/**
 * `T` if it can be sent as JSON, else something it doesn't fit.
 */
export type Json<T> = unknown extends T
  ? T
  : T extends bigint | symbol | ((...args: any[]) => any)
    ? never
    : { [K in keyof T]: Json<T[K]> };

/**
 * Adds your own GraphQL types. Each function returns the name of its type,
 * which you can use wherever a type goes: args, field types and fields of
 * other types.
 */
export type CustomTypes = {
  /**
   * Adds a custom scalar. `parse` validates incoming values and sets the
   * TypeScript type your resolvers see; throw a `RumbleError` to reject one.
   *
   * @example
   * ```ts
   * const Cents = r.scalar("Cents", { parse: (v) => Math.round(Number(v)) });
   * ```
   */
  scalar: {
    <const N extends string, T>(
      name: N,
      config: {
        description?: string;
        parse: (value: unknown) => T;
        serialize: (value: T) => unknown;
      },
    ): TypeRef<N, T>;
    <const N extends string, T>(
      name: N,
      config: {
        description?: string;
        parse: (value: unknown) => T;
        serialize?: undefined;
      } & ([T] extends [Json<T>]
        ? unknown
        : {
            /**
             * Turns a value into JSON; needed as `parse` returns non-JSON values.
             */
            serialize: (value: T) => unknown;
          }),
    ): TypeRef<N, T>;
  };

  /**
   * Adds an enum. Resolvers get and return its values as strings.
   *
   * @example
   * ```ts
   * const Mood = r.enumType("Mood", { values: ["HAPPY", "SAD"] });
   * ```
   */
  enumType<const N extends string, const V extends string>(
    name: N,
    config: { values: readonly V[]; description?: string },
  ): TypeRef<N, V>;

  /**
   * Adds an input object type for args. The optional `validate` checks the
   * whole value and returns what resolvers get.
   *
   * @example
   * ```ts
   * const PointInput = r.inputType("PointInput", {
   *   fields: { x: "Float", y: "Float" },
   * });
   * ```
   */
  inputType<
    const N extends string,
    const F extends TypeDefs<"input">,
    T = ArgsOf<F>,
  >(
    name: N,
    config: {
      fields: F & ExactDefs<F>;
      description?: string;
      validate?: (value: ArgsOf<F>) => T;
    },
  ): TypeRef<N, T, "input">;

  /**
   * Adds an object type for values your resolvers return.
   *
   * @example
   * ```ts
   * const Point = r.objectType("Point", {
   *   fields: { x: "Float", y: "Float" },
   * });
   * ```
   */
  objectType<const N extends string, const F extends TypeDefs<"output">>(
    name: N,
    config: { fields: F & ExactDefs<F>; description?: string },
  ): TypeRef<N, ArgsOf<F, OutputScalars>, "output">;
};
