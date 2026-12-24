import { type ClientConfig, requestsByField } from "./fields";
import { makeGraphQLMutationRequest } from "./request";
import type { QueryableObjectFromGeneratedTypes } from "./types";

/**
 * Builds `client.mutate`. The generated client calls it for you.
 */
export function makeMutation<
  Mutation extends Record<string, any>,
  IdField extends string = never,
>({ urqlClient, ...config }: ClientConfig<IdField>) {
  return requestsByField<
    QueryableObjectFromGeneratedTypes<Mutation, false, IdField>
  >((mutationName, input) =>
    makeGraphQLMutationRequest({
      ...config,
      client: urqlClient,
      mutationName,
      input,
    }),
  );
}
