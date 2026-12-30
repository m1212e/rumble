// Declarations of the generated `client` and of code returning query results name these types.
// Unexported, TypeScript inlines them: the `make…` return types over the whole schema, which never
// finishes (TS7's incremental check emits declarations of every changed file), and every result's
// data three times over.

export { rumbleExchange } from "./exchange";
export { makeMutation } from "./mutation";
export { makeQuery } from "./query";
export { ExportedClient, ResettableClient } from "./resettable";
export type { SubscriptionObject } from "./subscription";
export { makeSubscription } from "./subscription";

export type {
  QueryableObjectFromGeneratedTypes,
  QueryResult,
  Subscribeable,
  Unsubscriber,
} from "./types";
