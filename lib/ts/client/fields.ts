import type { Client, CombinedError } from "@urql/core";
import type { IntrospectionQuery } from "graphql";
import type { ExportedClient, ResettableClient } from "./resettable";

/**
 * What `makeQuery`, `makeSubscription` and `makeMutation` take.
 */
export type ClientConfig<IdField extends string> = {
  urqlClient: Client | ResettableClient | ExportedClient;
  schema: IntrospectionQuery;
  // any string, so a call naming its type arguments without the id field still compiles
  autoIncludeIdField?: IdField | string;
};

/**
 * What the ones whose results update take besides.
 */
export type ReactiveConfig<
  ForceReactivity extends boolean,
  IdField extends string,
> = ClientConfig<IdField> & {
  forceReactivity?: ForceReactivity;

  /**
   * Receives the errors of updates. A failed update keeps the last data.
   */
  onError?: (error: CombinedError) => void;
};

/**
 * An object whose every property `name` is `(input) => request(name, input)`.
 */
export function requestsByField<T>(
  request: (name: string, input: any) => unknown,
) {
  return new Proxy(
    {},
    {
      get: (_target, name) => (input: unknown) =>
        request(name as string, input),
    },
  ) as T;
}
