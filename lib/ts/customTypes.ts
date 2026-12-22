// `r.scalar`, `r.enumType`, `r.inputType`, `r.objectType`: the app's own
// GraphQL types. Each returns its name as a typed string, usable wherever a
// type string goes (args, field types, fields of other types), so the
// argument types of resolvers follow from it.
import type { EngineBuilder } from "#wasm";
import { RumbleError } from "./error";
import type {
  ArgsOf,
  ExactDefs,
  InputDefs,
  OutputDefs,
  TypeDef,
  TypeDefs,
  TypeKind,
  TypeRef,
} from "./types";

type JsonMember<T> = unknown extends T
  ? true
  : T extends string | number | boolean | null | undefined
    ? true
    : T extends (...args: any[]) => any
      ? false
      : T extends bigint | symbol
        ? false
        : T extends readonly (infer E)[]
          ? IsJson<E>
          : T extends object
            ? false extends { [K in keyof T]-?: IsJson<T[K]> }[keyof T]
              ? false
              : true
            : false;

/** Whether values of `T` can be sent as JSON without a `serialize`. */
type IsJson<T> = false extends JsonMember<T> ? false : true;

/** Without `serialize`, what `parse` returns has to be JSON. */
type SerializeNeeded<T> =
  IsJson<T> extends true
    ? unknown
    : {
        /** Turns a value into JSON; needed as `parse` returns non-JSON values. */
        serialize: (value: T) => unknown;
      };

/** The type ref of `name` whose values are `T`. */
const ref = <N extends string, T, K extends TypeKind = TypeKind>(name: N) =>
  name as TypeRef<N, T, K>;

/**
 * The GraphQL type string of a type definition: required unless
 * `nullable`, list items too (`["Int"]` is `[Int!]!`).
 */
export function graphqlType(def: TypeDef, where: string): string {
  const { type, nullable } =
    typeof def === "object" && def !== null && !Array.isArray(def)
      ? (def as { type: unknown; nullable?: boolean })
      : { type: def, nullable: false };
  let base: string;
  if (Array.isArray(type) && type.length === 1) {
    base = `[${graphqlType(type[0], where)}]`;
  } else if (
    typeof type === "string" &&
    /^[_A-Za-z][_0-9A-Za-z]*$/.test(type)
  ) {
    base = type;
  } else {
    throw new RumbleError(
      `rumble: ${where} has an invalid type ${JSON.stringify(type)}: use a scalar name like "String", a type rumble returned, or [type] for a list`,
    );
  }
  return nullable ? base : `${base}!`;
}

/** The `[name, GraphQL type]` pairs the engine takes for args and fields. */
export const typePairs = (defs: TypeDefs, where: string): [string, string][] =>
  Object.entries(defs).map(([name, def]) => [
    name,
    graphqlType(def, `${where} "${name}"`),
  ]);

export function customTypes(
  builder: EngineBuilder,
  ensureNotBuilt: (what: string) => void,
) {
  /**
   * Adds a custom scalar. `parse` validates incoming values and sets the
   * TypeScript type your resolvers see; throw a `RumbleError` to reject one.
   *
   * @example
   * ```ts
   * const Cents = r.scalar("Cents", { parse: (v) => Math.round(Number(v)) });
   * ```
   */
  function scalar<const N extends string, T>(
    name: N,
    config: {
      description?: string;
      parse: (value: unknown) => T;
      serialize: (value: T) => unknown;
    },
  ): TypeRef<N, T>;
  /**
   * Adds a custom scalar. `parse` validates incoming values and sets the
   * TypeScript type your resolvers see; throw a `RumbleError` to reject one.
   *
   * @example
   * ```ts
   * const Cents = r.scalar("Cents", { parse: (v) => Math.round(Number(v)) });
   * ```
   */
  function scalar<const N extends string, T>(
    name: N,
    config: {
      description?: string;
      parse: (value: unknown) => T;
      serialize?: undefined;
    } & SerializeNeeded<T>,
  ): TypeRef<N, T>;
  function scalar(
    name: string,
    config: {
      description?: string;
      parse: (value: unknown) => unknown;
      serialize?: (value: unknown) => unknown;
    },
  ) {
    ensureNotBuilt("scalar()");
    if (typeof config?.parse !== "function") {
      throw new RumbleError(
        `rumble: scalar "${name}" needs a \`parse\` function: it checks input values and gives the scalar its type`,
      );
    }
    builder.scalar(name, config.description, config.parse, config.serialize);
    return ref(name);
  }

  return {
    scalar,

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
    ) {
      ensureNotBuilt("enumType()");
      builder.enumType(name, config.description, [...config.values]);
      return ref<N, V>(name);
    },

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
    inputType<const N extends string, const F extends InputDefs, T = ArgsOf<F>>(
      name: N,
      config: {
        fields: F & ExactDefs<F>;
        description?: string;
        validate?: (value: ArgsOf<F>) => T;
      },
    ) {
      ensureNotBuilt("inputType()");
      builder.inputType(
        name,
        config.description,
        typePairs(config.fields, `input type "${name}" field`),
        config.validate,
      );
      return ref<N, T, "input">(name);
    },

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
    objectType<const N extends string, const F extends OutputDefs>(
      name: N,
      config: { fields: F & ExactDefs<F>; description?: string },
    ) {
      ensureNotBuilt("objectType()");
      builder.objectType(
        name,
        config.description,
        typePairs(config.fields, `object type "${name}" field`),
      );
      return ref<N, ArgsOf<F>, "output">(name);
    },
  };
}
