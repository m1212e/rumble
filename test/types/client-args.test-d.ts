/**
 * Type tests of the `__args` of the generated client's selections, checked by
 * `tsc --noEmit`. A field whose arguments are all optional is generated as
 * `(p?: A) => X`; its `__args` used to go unchecked, so a misspelled or
 * mistyped argument only failed at runtime. Ported from main's
 * test/src/types/client-args.test-d.ts.
 */

import { expectTypeOf } from "bun:test";
import type { makeSubscription } from "../../lib/ts/client/subscription";
import type {
  QueryableObjectFromGeneratedTypes,
  Subscribeable,
} from "../../lib/ts/client/types";

type Kind = "NATION" | "CUSTOM";

// the shapes the client generator writes
type Item = {
  id: string;
  name: string;
  children: (p?: { where?: { name?: string | null } | null }) => Item[];
  parent: () => Item | null;
  label: (p: { locale: string }) => string;
  note: (p?: { short?: boolean | null }) => string;
};

type Query = {
  items: (p?: {
    limit?: number | null;
    where?: { kind?: Kind | null } | null;
  }) => Item[];
  item: (p: { id: string }) => Item;
  latest: () => Item;
  count: (p?: { where?: { kind?: Kind | null } | null }) => number;
  now: Date;
  nextDay: (p: { after: Date }) => Date | null;
  days: (p?: { limit?: number | null }) => Date[];
  data: (p?: { path?: string | null }) => any;
  maybe: () => Item | null;
  slots: (p?: { limit?: number | null }) => (Item | null)[] | null;
  grid: () => Item[][];
  opaque: (p: { of: string }) => unknown;
  opaques: (p?: { of?: string }) => (unknown[] | null)[];
};

declare const query: QueryableObjectFromGeneratedTypes<Query, false>;
declare const subscription: ReturnType<typeof makeSubscription<Query>>;

// --- optional arguments: may be left out, are checked when given ---

query.items({ id: true });
query.items({ __args: { limit: 3, where: { kind: "NATION" } }, id: true });
query.items({ __args: { limit: null }, id: true });
// @ts-expect-error a misspelled argument
query.items({ __args: { limt: 3 }, id: true });
// @ts-expect-error a mistyped argument
query.items({ __args: { limit: "3" }, id: true });
// @ts-expect-error an enum filter takes the value itself, not an operator object
query.items({ __args: { where: { kind: { in: ["NATION"] } } }, id: true });
// @ts-expect-error not a value of the enum
query.items({ __args: { where: { kind: "OTHER" } }, id: true });

// the subscription twins take the arguments of their queries
subscription.items({ id: true });
subscription.items({ __args: { limit: 3 }, id: true });
subscription.item({ __args: { id: "1" }, name: true });
// @ts-expect-error a misspelled argument
subscription.items({ __args: { limt: 3 }, id: true });
// @ts-expect-error the id is required
subscription.item({ name: true });

// --- required arguments stay required ---

query.item({ __args: { id: "1" }, name: true });
// @ts-expect-error the id is required
query.item({ name: true });
// @ts-expect-error a mistyped argument
query.item({ __args: { id: 1 }, name: true });

// --- a selection selects something ---

// @ts-expect-error an empty selection
query.items({});
// (a field that doesn't exist, `{ id: true, nope: true }`, is not rejected:
// the selection is a type parameter, so excess properties pass)

// --- fields without arguments take none ---

query.latest({ id: true });

// --- relations: optional arguments are checked there too ---

query.items({ id: true, children: { id: true } });

query.items({
  id: true,
  children: { __args: { where: { name: "a" } }, id: true },
});

query.items({
  id: true,
  // @ts-expect-error a misspelled argument of a relation
  children: { __args: { where: { nme: "a" } }, id: true },
});

query.items({ id: true, parent: { name: true } });
query.items({ id: true, label: { __args: { locale: "de" } } });
// @ts-expect-error a scalar field's required arguments
query.items({ id: true, label: true });
// a scalar field with optional arguments: include it, or give them
query.items({ id: true, note: true });
query.items({ id: true, note: { __args: { short: true } } });
// @ts-expect-error a mistyped argument of a scalar field
query.items({ id: true, note: { __args: { short: "yes" } } });

// --- a scalar result: the arguments are the whole input ---

query.count({ __args: { where: { kind: "CUSTOM" } } });
// @ts-expect-error a misspelled argument
query.count({ __args: { wher: { kind: "CUSTOM" } } });

// --- what awaiting gives ---

export async function results() {
  // values are only themselves, and optional arguments may be left out
  expectTypeOf(await query.count()).toEqualTypeOf<number>();
  expectTypeOf(await query.count({})).toEqualTypeOf<number>();
  expectTypeOf(await query.now()).toEqualTypeOf<Date>();
  expectTypeOf(await query.data()).toBeAny();
  expectTypeOf(
    await query.nextDay({ __args: { after: new Date() } }),
  ).toEqualTypeOf<Date | null>();
  // @ts-expect-error a required argument
  query.nextDay();

  // a list of values has nothing to select either
  expectTypeOf((await query.days())[0]!).toEqualTypeOf<Date>();

  // nulls and lists stay as the API declares them
  const maybe = await query.maybe({ id: true });
  expectTypeOf(maybe?.id).toEqualTypeOf<string | undefined>();
  // @ts-expect-error it may be null
  maybe.id;
  // the request itself never is
  query.maybe({ id: true }).subscribe((item) => item?.id);

  const slots = await query.slots({ id: true });
  expectTypeOf(slots).toEqualTypeOf<
    | (({ id: string } | null)[] & Subscribeable<({ id: string } | null)[]>)
    | null
  >();

  const grid = await query.grid({ children: { name: true } });
  expectTypeOf(grid[0]![0]!).toEqualTypeOf<{ children: { name: string }[] }>();
}

// --- a scalar that does not say what its values are is a value ---

query.opaque({ __args: { of: "a" } });
query.opaques();
query.opaques({ __args: { of: "a" } });
// @ts-expect-error there is nothing to select
query.opaque({ __args: { of: "a" }, id: true });
