import { type ReactiveConfig, requestsByField } from "./fields";
import { makeGraphQLQueryRequest } from "./request";
import type { QueryableObjectFromGeneratedTypes } from "./types";

/**
 * Builds `client.query`. The generated client calls it for you; call it
 * yourself to pass options like `onError`.
 */
export function makeQuery<
  Query extends Record<string, any>,
  ForceReactivity extends boolean = false,
  IdField extends string = never,
>({ urqlClient, ...config }: ReactiveConfig<ForceReactivity, IdField>) {
  return requestsByField<
    QueryableObjectFromGeneratedTypes<Query, ForceReactivity, IdField>
  >((queryName, input) =>
    makeGraphQLQueryRequest({
      ...config,
      client: urqlClient,
      queryName,
      input,
    }),
  );
}
