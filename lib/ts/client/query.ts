import type { Client, CombinedError } from "@urql/core";
import type { IntrospectionQuery } from "graphql";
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
>({
  urqlClient,
  forceReactivity,
  schema,
  autoIncludeIdField,
  onError,
}: {
  urqlClient: Client;
  forceReactivity?: ForceReactivity;
  schema: IntrospectionQuery;
  // any string, so a call naming its type arguments without the id field still compiles
  autoIncludeIdField?: IdField | string;

  /** Receives the errors of refreshes. A failed refresh keeps the last data. */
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
            forceReactivity,
            schema,
            autoIncludeIdField,
            onError,
          });
        };
      },
    },
  ) as QueryableObjectFromGeneratedTypes<Query, ForceReactivity, IdField>;
}
