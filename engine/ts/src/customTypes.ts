// `r.scalar`, `r.enumType`, `r.inputType`, `r.objectType`: the app's own
// GraphQL types. Each returns its name as a typed string, usable wherever a
// type string goes (args, field types, fields of other types), so the
// argument types of resolvers follow from it.
import type { EngineBuilder } from "#wasm";
import type { ArgsOf, TypeRef } from "./types";

type Fields = Record<string, string>;

/** The type ref of `name` whose values are `T` (or null). */
const ref = <N extends string, T>(name: N) =>
  name as TypeRef<N, T | null | undefined>;

const pairs = (fields: Fields) => Object.entries(fields);

export function customTypes(
  builder: EngineBuilder,
  ensureNotBuilt: (what: string) => void,
) {
  return {
    /**
     * A scalar. `parse` checks and normalizes input values, `serialize`
     * output values; throw a `RumbleError` to reject one.
     */
    scalar<const N extends string, T = unknown>(
      name: N,
      config: {
        description?: string;
        parse?: (value: unknown) => T;
        serialize?: (value: T) => unknown;
      } = {},
    ) {
      ensureNotBuilt("scalar()");
      builder.scalar(name, config.description, config.parse, config.serialize);
      return ref<N, T>(name);
    },

    /** An enum; resolvers get and return its values as strings. */
    enumType<const N extends string, const V extends string>(
      name: N,
      config: { values: readonly V[]; description?: string },
    ) {
      ensureNotBuilt("enumType()");
      builder.enumType(name, config.description, [...config.values]);
      return ref<N, V>(name);
    },

    /**
     * An input object. `validate` runs on the whole value once its fields
     * are parsed and returns the value resolvers get.
     */
    inputType<const N extends string, const F extends Fields, T = ArgsOf<F>>(
      name: N,
      config: {
        fields: F;
        description?: string;
        validate?: (value: ArgsOf<F>) => T;
      },
    ) {
      ensureNotBuilt("inputType()");
      builder.inputType(
        name,
        config.description,
        pairs(config.fields),
        config.validate,
      );
      return ref<N, T>(name);
    },

    /** An object type whose fields are read from the value a resolver returns. */
    objectType<const N extends string, const F extends Fields>(
      name: N,
      config: { fields: F; description?: string },
    ) {
      ensureNotBuilt("objectType()");
      builder.objectType(name, config.description, pairs(config.fields));
      return ref<N, ArgsOf<F>>(name);
    },

    /** The non-null form of a type ref: `nonNull(Mood)` is `Mood!`. */
    nonNull<N extends string, T>(type: TypeRef<N, T>) {
      return `${type}!` as TypeRef<`${N}!`, NonNullable<T>>;
    },

    /** The list form of a type ref: `list(nonNull(Mood))` is `[Mood!]`. */
    list<N extends string, T>(type: TypeRef<N, T>) {
      return `[${type}]` as TypeRef<`[${N}]`, T[] | null | undefined>;
    },
  };
}
