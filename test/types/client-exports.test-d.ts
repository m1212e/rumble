/**
 * The return types of the `make…` helpers and of their fields must stay
 * importable from the client entry. A declaration emit of the generated
 * `client` names them; when it cannot, it inlines them over the whole schema
 * and runs out of memory. Ported from main's
 * test/src/types/client-exports.test-d.ts; `makeLiveQuery` is gone
 * (94c66c2): `makeSubscription` subscribes to the query twins.
 */

import { expectTypeOf } from "bun:test";
import type * as client from "../../lib/ts/client/index";
import type {
  makeMutation,
  makeQuery,
  makeSubscription,
  QueryableObjectFromGeneratedTypes,
  QueryResult,
  Subscribeable,
  SubscriptionObject,
  Unsubscriber,
} from "../../lib/ts/client/index";

// what the client entry offers
expectTypeOf<keyof typeof client>().toEqualTypeOf<
  | "makeMutation"
  | "makeQuery"
  | "makeSubscription"
  | "ResettableClient"
  | "rumbleExchange"
>();

// @ts-expect-error the client reads dates itself
type _GoneToo = typeof client.nativeDateExchange;

// @ts-expect-error liveQuery is gone, subscriptions do what it did
type _Gone = typeof client.makeLiveQuery;

type Query = { item: (p: { id: string }) => { id: string } };

declare const query: ReturnType<typeof makeQuery<Query, false, "id">>;
declare const mutation: ReturnType<typeof makeMutation<Query, "id">>;
declare const subscription: ReturnType<
  typeof makeSubscription<Query, false, "id">
>;

// `satisfies` passes for `any`: make sure the helpers are typed at all
expectTypeOf(query).not.toBeAny();
expectTypeOf(mutation).not.toBeAny();
expectTypeOf(subscription).not.toBeAny();
query satisfies QueryableObjectFromGeneratedTypes<Query, false, "id">;
mutation satisfies QueryableObjectFromGeneratedTypes<Query, false, "id">;
subscription satisfies SubscriptionObject<Query, false, "id">;
subscription satisfies QueryableObjectFromGeneratedTypes<Query, false, "id">;

const item = query.item({ __args: { id: "1" }, id: true });
expectTypeOf(item).not.toBeAny();
item satisfies QueryResult<{ id: string }, false>;
item satisfies Subscribeable<{ id: string } | undefined>;
item.subscribe(() => {}) satisfies Unsubscriber;

// a subscription answers like a query: awaiting gives the first result
const live = subscription.item({ __args: { id: "1" }, id: true });
expectTypeOf(live).not.toBeAny();
live satisfies QueryResult<{ id: string }, false>;

export async function firstResult() {
  const first = await live;
  expectTypeOf(first.id).toEqualTypeOf<string>();

  // the awaited result is itself subscribable for the later ones
  first.subscribe((value) => {
    expectTypeOf(value).toEqualTypeOf<{ id: string }>();
  }) satisfies Unsubscriber;
}

// forced reactivity: the awaited value is only a store, never the data
declare const reactive: ReturnType<typeof makeSubscription<Query, true>>;

export async function forced() {
  const r = await reactive.item({ __args: { id: "1" }, id: true });
  expectTypeOf(r).not.toBeAny();
  r satisfies Subscribeable<{ id: string }>;
  // @ts-expect-error the data is only reachable through subscribe
  r.id;
}
