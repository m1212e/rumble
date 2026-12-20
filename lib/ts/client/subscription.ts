import type { Client, CombinedError } from "@urql/core";
import type { IntrospectionQuery } from "graphql";
import { makeGraphQLQueryRequest } from "./request";
import type { QueryableObjectFromGeneratedTypes } from "./types";

/**
 * Subscriptions, typed like queries: awaiting one gives its first result, subscribing to it every
 * later one. A query's subscription twin sends the current result first and again after each change.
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
  /** Hears every error result a subscription skips, keeping its last data. */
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
