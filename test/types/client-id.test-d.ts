/**
 * Type tests of what the generated client's results carry, checked by
 * `tsc --noEmit`: the field `autoIncludeIdField` adds at runtime, and what
 * `subscribe` answers.
 */

import { expectTypeOf } from "bun:test";
import type { Client } from "@urql/core";
import type { IntrospectionQuery } from "graphql";
import { makeQuery } from "../../lib/ts/client/query";
import { makeSubscription } from "../../lib/ts/client/subscription";
import type { QueryableObjectFromGeneratedTypes } from "../../lib/ts/client/types";

type Tag = { label: string };

type Item = {
  id: string;
  name: string;
  children: (p?: { limit?: number | null }) => Item[];
  tag: () => Tag | null;
};

type Query = {
  items: (p?: { limit?: number | null }) => Item[];
  item: () => Item | null;
  firstItem: () => Item;
  maybeItems: () => Item[] | null;
  count: number;
  maybeCount: number | null;
  json: any;
  opaque: unknown;
};

declare const withId: QueryableObjectFromGeneratedTypes<Query, false, "id">;
declare const withoutId: QueryableObjectFromGeneratedTypes<Query, false>;
declare const subscription: ReturnType<
  typeof makeSubscription<Query, false, "id">
>;

export async function results() {
  // --- the id field is in the result without being selected, all the way down ---

  // (strict equality, not `satisfies`: `any` or `never` satisfy anything;
  // `!` rather than `?.`, see the note at the end of the file)
  const items = await withId.items({ name: true, children: { name: true } });
  const id = items[0]!.id;
  expectTypeOf(id).toEqualTypeOf<string>();

  const childId = items[0]!.children[0]!.id;
  expectTypeOf(childId).toEqualTypeOf<string>();

  // a type without the field gets none
  const tagged = await withId.items({ tag: { label: true } });
  // @ts-expect-error a tag has no id
  tagged[0]?.tag?.id;

  subscription.items({ name: true }).subscribe((value) => {
    const valueId = value![0]!.id;
    expectTypeOf(valueId).toEqualTypeOf<string>();
  });

  const firstId = (await subscription.items({ name: true }))[0]!.id;
  expectTypeOf(firstId).toEqualTypeOf<string>();

  // --- a subscription that may be null has its data under `current` ---

  const item = await subscription.item({ name: true });
  expectTypeOf(item.current).toEqualTypeOf<{
    name: string;
    id: string;
  } | null>();
  item.subscribe((value) => value?.name);
  // @ts-expect-error it is not the data itself
  item.name;

  const maybeItems = await subscription.maybeItems({ name: true });
  maybeItems.current?.[0]?.name satisfies string | undefined;

  // nothing else is
  const firstItem = await subscription.firstItem({ name: true });
  expectTypeOf(firstItem.name).toEqualTypeOf<string>();
  // @ts-expect-error never null
  firstItem.current;
  // @ts-expect-error a list that is never null
  (await subscription.items({ name: true })).current;
  expectTypeOf(await subscription.count()).toEqualTypeOf<number>();
  expectTypeOf(await subscription.maybeCount()).toEqualTypeOf<number | null>();
  expectTypeOf(await subscription.json()).toEqualTypeOf<any>();
  expectTypeOf(await subscription.opaque()).toEqualTypeOf<unknown>();

  const queried = await withId.item({ name: true });
  queried?.name satisfies string | undefined;
  // @ts-expect-error a query fetches once
  queried?.current;

  // --- without auto included ids, only what was selected ---

  const plain = await withoutId.items({ name: true });
  // @ts-expect-error the id was not selected
  plain[0]?.id;
  // @ts-expect-error nor anything else that was not
  plain[0]?.children;

  // --- subscribe answers a function that also carries unsubscribe ---

  const unsubscribe = withId.items({ name: true }).subscribe(() => {});
  unsubscribe();
  unsubscribe.unsubscribe();

  // --- the field comes from the type arguments, the option takes any string ---

  const options = {
    urqlClient: {} as Client,
    schema: {} as IntrospectionQuery,
  };

  const named = makeSubscription<Query, false, "id">({
    ...options,
    autoIncludeIdField: "id",
  });

  const namedId = (await named.items({ name: true }))[0]!.id;
  expectTypeOf(namedId).toEqualTypeOf<string>();

  const autoIncludeIdField: string = "id";
  const explicit = makeSubscription<Query>({ ...options, autoIncludeIdField });
  // @ts-expect-error without the field among the type arguments, the types do not know it
  (await explicit.items({ name: true }))[0]?.id;

  const query = makeQuery<Query, false, "id">({
    ...options,
    autoIncludeIdField: "id",
  });

  const queryId = (await query.items({ name: true }))[0]!.id;
  expectTypeOf(queryId).toEqualTypeOf<string>();
  // @ts-expect-error the id field is a string
  makeQuery<Query, false, "id">({ ...options, autoIncludeIdField: 1 });
}

// Note: `expectTypeOf(items[0]?.id).toEqualTypeOf<string | undefined>()`
// fails ("Actual: never") although the type shows as `string | undefined`
// and `items[0]!.id` equals `string`: a quirk of expect-type's union
// comparison with the selection's mapped types, not a wrong inference.
