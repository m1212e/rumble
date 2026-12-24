import type { argsKey } from "./request";
import type {
  ArgsSelection,
  DeriveArrayType,
  DeriveNullability,
  ExtractGQLTypeFromField,
  RequireAtLeastOneFieldSet,
  UnArray,
} from "./utilTypes";

//TODO: Find out how to sanely refactor these types

/**
 * The fields of `client.query`, `client.subscribe` and `client.mutate`. Call
 * one with the fields to select.
 *
 * `IdField` is the field `autoIncludeIdField` adds to every result.
 */
export type QueryableObjectFromGeneratedTypes<
  Q,
  ForceReactivity extends boolean,
  IdField extends string = never,
> = {
  // do we have a simple type or a function that returns a type?
  [Key in keyof Q]: Q[Key] extends (p: infer QueryArgs) => infer QueryResponse
    ? NonNullable<QueryResponse> extends object
      ? <
          // the selection, with the field's arguments under the args key if it takes any
          Selected extends ObjectFieldSelection<
            UnArray<NonNullable<QueryResponse>>
          > &
            ArgsSelection<QueryArgs>,
        >(
          s: Selected,
        ) => DeriveNullability<
          // transfer nullability from the original response type to the returned type
          QueryResponse,
          // wrap it in a return
          QueryResult<
            DeriveArrayType<
              // transfer array-ness from the original response type to the returned type
              QueryResponse,
              // apply the selection to get the final type
              ApplySelection<
                ExtractGQLTypeFromField<QueryResponse>,
                Selected,
                IdField
              >
            >,
            ForceReactivity
          >
        >
      : // scalar return type with args — args passed via __args key, no field selection needed
        (p: {
          [argsKey]: QueryArgs;
        }) => QueryResult<QueryResponse, ForceReactivity>
    : // if it's a simple type with no args, we just return the type wrapped in a response
      () => QueryResult<Q[Key], ForceReactivity>;
};

/**
 * Picks the fields to fetch: `true` for a value, an object for a relation.
 * Pass arguments under `__args`.
 *
 * @example
 * ```ts
 * const user = await client.query.user({
 *   __args: { id },
 *   posts: { title: true },
 * });
 * ```
 */
export type ObjectFieldSelection<O> = RequireAtLeastOneFieldSet<{
  [Key in keyof O]: NonNullable<UnArray<O[Key]>> extends (p: infer P) => infer A
    ? unknown extends P
      ? NonNullable<UnArray<A>> extends object
        ? // object return without args — just field selection
          ObjectFieldSelection<UnArray<NonNullable<A>>>
        : // scalar return without args — include or not
          boolean
      : NonNullable<UnArray<A>> extends object
        ? // object return with args — field selection and the args, optional if they all are
          ObjectFieldSelection<UnArray<NonNullable<A>>> & ArgsSelection<P>
        : undefined extends P
          ? // scalar return with optional args — include or not, or give the args
            boolean | ArgsSelection<P>
          : // scalar return with required args — only need args, no field selection
            { [argsKey]: P }
    : // non-function field — include or not
      boolean;
}>;

/**
 * The result type of a selection, plus `IdField` where the type has it.
 */
export type ApplySelection<
  Object,
  Selection,
  IdField extends string = never,
> = {
  [Key in (keyof Selection | IdField) & keyof Object]: Object[Key] extends (
    p: infer _RequestArgs,
  ) => infer FieldResponse
    ? DeriveNullability<
        FieldResponse,
        DeriveArrayType<
          NonNullable<FieldResponse>,
          ApplySelection<
            ExtractGQLTypeFromField<FieldResponse>,
            Key extends keyof Selection ? Selection[Key] : never,
            IdField
          >
        >
      >
    : Object[Key];
};

/**
 * Stops a subscription. Call it, or its `unsubscribe`, so it works as a
 * Svelte store and as an observable.
 */
export type Unsubscriber = (() => void) & { unsubscribe: () => void };

/**
 * A value to subscribe to for updates. Works as a Svelte store.
 */
export type Subscribeable<Data> = {
  subscribe: (subscription: (value: Data) => void) => Unsubscriber;
};

/**
 * A client result. Await it for the data, or subscribe to it for updates.
 *
 * @example
 * ```ts
 * const stop = client.query.users({ id: true }).subscribe(console.log);
 * ```
 */
export type QueryResult<
  Data,
  ForceReactivity extends boolean,
> = ForceReactivity extends true
  ? Promise<Subscribeable<Data>> & Subscribeable<Data | undefined>
  : // if this is a primitive type, we can't merge the Subscribeable with the Data type, therefore check for object type
    Data extends object
    ? Promise<Subscribeable<Data> & Data> & Subscribeable<Data | undefined>
    : Promise<Subscribeable<Data>> & Subscribeable<Data | undefined>;
