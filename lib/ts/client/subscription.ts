import { type ReactiveConfig, requestsByField } from "./fields";
import { makeGraphQLQueryRequest } from "./request";
import type { QueryableObjectFromGeneratedTypes } from "./types";

/**
 * Builds `client.subscribe`. The generated client calls it for you; call it
 * yourself to pass options like `onError`.
 */
export function makeSubscription<
  Subscription extends Record<string, any>,
  ForceReactivity extends boolean = false,
  IdField extends string = never,
>({ urqlClient, ...config }: ReactiveConfig<ForceReactivity, IdField>) {
  return requestsByField<
    SubscriptionObject<Subscription, ForceReactivity, IdField>
  >((queryName, input) =>
    makeGraphQLQueryRequest({
      ...config,
      client: urqlClient,
      operationVerb: "subscription",
      queryName,
      input,
    }),
  );
}

export type SubscriptionObject<
  S,
  ForceReactivity extends boolean = false,
  IdField extends string = never,
> = QueryableObjectFromGeneratedTypes<S, ForceReactivity, IdField, true>;
