// GraphQL types as you write them, like `{ type: "Int", nullable: true }`, the
// TypeScript types of their values, and the functions that add your own.

import type { customType } from "drizzle-orm/pg-core";
import type { NormalizedAddress } from "#wasm";
import type { JsonSchema } from "./jsonSchema";

/**
 * The scalars every rumble schema has, as arguments arrive.
 */
type Scalars = {
  String: string;
  ID: string;
  Int: number;
  Float: number;
  BigInt: number;
  Decimal: string;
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
  "ID" | "BigInt" | "Decimal" | "DateTime" | "Date"
> & {
  ID: string | number | bigint;
  BigInt: number | bigint;
  Decimal: string | number;
  DateTime: string | Date;
  Date: string | Date;
};

declare const valueType: unique symbol;
declare const typeKind: unique symbol;
declare const resultType: unique symbol;

export type TypeKind = "input" | "output";

/**
 * What a type of yours stands for: its values, and where it can be used.
 */
type Typed<T, Kind extends TypeKind> = {
  readonly [valueType]: T;
  // a parameter, so a ref fits where each kind it has is asked for
  readonly [typeKind]: (kind: Kind) => void;
};

/**
 * A type you defined, e.g. with `r.enumType`. Use it as a `type`.
 *
 * @example
 * ```ts
 * const Mood = r.enumType("Mood", { values: ["HAPPY", "SAD"] });
 * r.queryField("mood", { type: Mood, resolve: () => "HAPPY" });
 * ```
 */
export type TypeRef<N extends string, T, Kind extends TypeKind = TypeKind> = N &
  Typed<T, Kind>;

/**
 * An object type you defined with `r.objectType`. Resolvers may also return
 * functions for its fields.
 */
export type ObjectTypeRef<
  N extends string,
  F extends TypeDefs<"output">,
> = TypeRef<N, ArgsOf<F, OutputScalars>, "output"> & {
  readonly [resultType]: ResultsOf<F>;
};

/**
 * A scalar you made with `scalar()`. Use it as a `type`, and its `column` in
 * your Drizzle schema.
 */
export type Scalar<N extends string, T> = Typed<T, TypeKind> & {
  readonly name: N;

  /**
   * A Drizzle column that holds values of this scalar, `text` unless you say
   * otherwise. The API shows it as this scalar, and filters and writes check
   * their values, also those of your own Drizzle queries. Keys stay an `ID`.
   *
   * @example
   * ```ts
   * slug: Slug.column().notNull(),
   * price: Cents.column({ sqlType: "integer" }),
   * ```
   */
  readonly column: [T] extends [string | number] ? ScalarColumn<T> : never;
};

/**
 * Drizzle's column builder for the values of a scalar.
 */
export type ScalarColumn<T> = [T] extends [string]
  ? ReturnType<
      typeof customType<{
        data: T;
        driverData: string;
        config: { sqlType?: "text" | "varchar" | `varchar(${number})` };
      }>
    >
  : ReturnType<
      typeof customType<{
        data: T;
        driverData: number;
        config: {
          sqlType: "smallint" | "integer" | "real" | "double precision";
        };
        configRequired: true;
      }>
    >;

type ScalarConfig<T> = {
  description?: string;
  parse: (value: unknown) => T;

  /**
   * What the values look like to clients, for the descriptions of REST and MCP
   * and the types of the generated client. Not needed if the scalar has a column and no `serialize`: clients get
   * what the column holds.
   */
  jsonSchema?: JsonSchema;
};

/**
 * Makes a scalar. TypeScript reads `parse` before it looks at `serialize`, so
 * there is one signature with it and one without.
 */
export type MakeScalar = {
  <const N extends string, T>(
    name: N,
    config: ScalarConfig<T> & { serialize: (value: T) => unknown },
  ): Scalar<N, T>;
  <const N extends string, T>(
    name: N,
    config: ScalarConfig<T> & { serialize?: undefined } & ([T] extends [Json<T>]
        ? unknown
        : {
            /**
             * Turns a value into JSON; needed as `parse` returns non-JSON values.
             */
            serialize: (value: T) => unknown;
          }),
  ): Scalar<N, T>;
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
  keyof Scalars | Typed<unknown, Kind> | readonly [TypeDef<Kind>];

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
 * What resolvers return for a type: its value, or an object with functions
 * for some of its fields.
 */
export type ResultOf<Def> = Def extends { type: infer Spec; nullable: true }
  ? ResultOf<Spec> | null | undefined
  : Def extends { type: infer Spec }
    ? ResultOf<Spec>
    : Def extends { readonly [resultType]: infer T }
      ? T
      : Def extends readonly [infer Item]
        ? ResultOf<Item>[]
        : ValueOf<Def, OutputScalars>;

type FieldResult<T> = T | (() => T | Promise<T>);

type ResultsOf<Defs> = Simplify<
  {
    readonly [K in Exclude<keyof Defs, NullableKeys<Defs>>]: FieldResult<
      ResultOf<Defs[K]>
    >;
  } & {
    readonly [K in NullableKeys<Defs>]?: FieldResult<ResultOf<Defs[K]>>;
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
   * Adds an object type for values your resolvers return. A function in place
   * of a field's value is only called when a client requests the field. What
   * you `await` before you return the object is always loaded.
   *
   * @example
   * ```ts
   * const Point = r.objectType("Point", {
   *   fields: { x: "Float", y: "Float" },
   * });
   *
   * r.queryField("point", {
   *   type: Point,
   *   resolve: () => ({ x: 1, y: () => loadY() }),
   * });
   * ```
   */
  objectType<const N extends string, const F extends TypeDefs<"output">>(
    name: N,
    config: { fields: F & ExactDefs<F>; description?: string },
  ): ObjectTypeRef<N, F>;
};
