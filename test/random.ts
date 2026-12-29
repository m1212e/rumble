// Random but repeatable test data. A failing test names its seed, and
// RUMBLE_TEST_SEED=<seed> makes the same data again.

/**
 * The seed random tests start from.
 */
export const SEED = Number(process.env.RUMBLE_TEST_SEED ?? 1);

/**
 * Pseudo random values (mulberry32) that depend on `seed` only.
 */
export function random(seed = SEED) {
  let state = seed >>> 0;

  const next = () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = Math.imul(state ^ (state >>> 15), state | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 2 ** 32;
  };

  const int = (min: number, max: number) =>
    min + Math.floor(next() * (max - min + 1));

  return {
    /**
     * A whole number from `min` to `max`, both included.
     */
    int,

    /**
     * True with the probability `p`.
     */
    chance: (p: number) => next() < p,

    pick: <T>(items: readonly T[]): T => items[int(0, items.length - 1)]!,

    /**
     * Each of `items` with the probability `p`, in their order.
     */
    some: <T>(items: readonly T[], p = 0.5): T[] =>
      items.filter(() => next() < p),
  };
}

export type Random = ReturnType<typeof random>;
