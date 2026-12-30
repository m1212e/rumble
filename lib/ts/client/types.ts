import type { argsKey } from "./operation";
import type {
  ArgsSelection,
  IsSelectable,
  RequireAtLeastOneFieldSet,
  Unwrapped,
} from "./utilTypes";

/**
 * The fields of `client.query`, `client.subscribe` and `client.mutate`. Call
 * one with the fields to select.
 *
 * `IdField` is the field `autoIncludeIdField` adds to every result. `IsLive` is
 * set for `client.subscribe`.
 */
export type QueryableObjectFromGeneratedTypes<
  Q,
  ForceReactivity extends boolean,
  IdField extends string = never,
  IsLive extends boolean = false,
> = {
  [Key in keyof Q]: Q[Key] extends (p: infer Args) => infer Response
    ? IsSelectable<Response> extends true
      ? <
          // the selection, with the field's arguments under the args key if it takes any
          Selection extends ObjectFieldSelection<Unwrapped<Response>> &
            ArgsSelection<Args>,
        >(
          s: Selection,
        ) => QueryResult<
          Selected<Response, Selection, IdField>,
          ForceReactivity,
          IsLive
        >
      : // a value: there is nothing to select, only arguments to give
        (
          ...input: undefined extends Args
            ? [input?: ArgsSelection<Args>]
            : [input: ArgsSelection<Args>]
        ) => QueryResult<Response, ForceReactivity, IsLive>
    : () => QueryResult<Q[Key], ForceReactivity, IsLive>;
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
  [Key in keyof O]: O[Key] extends (p: infer Args) => infer Response
    ? IsSelectable<Response> extends true
      ? ObjectFieldSelection<Unwrapped<Response>> & ArgsSelection<Args>
      : undefined extends Args
        ? // optional arguments: include it or not, or give them
          boolean | ArgsSelection<Args>
        : { [argsKey]: Args }
    : boolean;
}>;

/**
 * `T` with only the selected fields of the objects in it. Lists and nulls stay
 * as they are.
 */
export type Selected<
  T,
  Selection,
  IdField extends string = never,
> = T extends null
  ? T
  : T extends readonly (infer Item)[]
    ? Selected<Item, Selection, IdField>[]
    : ApplySelection<T, Selection, IdField>;

/**
 * The result type of a selection, plus `IdField` where the type has it.
 */
export type ApplySelection<
  Object,
  Selection,
  IdField extends string = never,
> = {
  [Key in (keyof Selection | IdField) & keyof Object]: Object[Key] extends (
    p: infer _Args,
  ) => infer Response
    ? IsSelectable<Response> extends true
      ? Selected<
          Response,
          Key extends keyof Selection ? Selection[Key] : never,
          IdField
        >
      : Response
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
  IsLive extends boolean = false,
> = Promise<
  IsLive extends true
    ? AwaitedLive<Data, ForceReactivity>
    : Awaitable<Data, ForceReactivity>
> &
  Subscribeable<Data | undefined>;

/**
 * What awaiting a subscription gives. An object can't become null later, so
 * data that may be null is under `current`.
 *
 * @example
 * ```ts
 * const draft = await client.subscribe.myDraft({ text: true });
 * draft.current?.text;
 * ```
 */
type AwaitedLive<Data, ForceReactivity extends boolean> = 0 extends 1 & Data
  ? Data
  : null extends Data
    ? ForceReactivity extends true
      ? Subscribeable<Data>
      : Subscribeable<Data> & { readonly current: Data }
    : Awaitable<Data, ForceReactivity>;

/**
 * What awaiting gives: objects and lists can be subscribed to as well, other
 * values are only themselves.
 */
type Awaitable<Data, ForceReactivity extends boolean> = 0 extends 1 & Data
  ? Data
  : Data extends Date
    ? Data
    : Data extends object
      ? ForceReactivity extends true
        ? Subscribeable<Data>
        : Subscribeable<Data> & Data
      : Data;
