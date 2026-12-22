import type { Client, CombinedError } from "@urql/core";
import type { IntrospectionQuery } from "graphql";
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
>({
  urqlClient,
  schema,
  forceReactivity,
  autoIncludeIdField,
  onError,
}: {
  urqlClient: Client;
  schema: IntrospectionQuery;
  forceReactivity?: ForceReactivity;
  // any string, so a call naming its type arguments without the id field still compiles
  autoIncludeIdField?: IdField | string;

  /** Receives the errors of updates. A failed update keeps the last data. */
  onError?: (error: CombinedError) => void;
}) {
  return new Proxy(
    {},
    {
      get: (_target, prop) => {
        return (input?: Record<string, any>) => {
          return makeGraphQLQueryRequest({
            queryName: prop as string,
            input,
            client: urqlClient,
            operationVerb: "subscription",
            forceReactivity,
            schema,
            autoIncludeIdField,
            onError,
          });
        };
      },
    },
  ) as SubscriptionObject<Subscription, ForceReactivity, IdField>;
}

export type SubscriptionObject<
  S,
  ForceReactivity extends boolean = false,
  IdField extends string = never,
> = QueryableObjectFromGeneratedTypes<S, ForceReactivity, IdField>;
