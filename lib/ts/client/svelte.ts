// Svelte's reactivity for results. Svelte is optional.

import { isEqual } from "es-toolkit";
import type { LiveData } from "./liveData";

type CreateSubscriber = typeof import("svelte/reactivity").createSubscriber;

/**
 * Loads Svelte's `createSubscriber`. Without Svelte, it gives one that never
 * subscribes.
 */
export function loadCreateSubscriber(): Promise<CreateSubscriber> {
  return import("svelte/reactivity")
    .then((m) => m.createSubscriber)
    .catch(() => () => () => {});
}

/**
 * What `createSubscriber` starts when an effect reads the data: it tells Svelte
 * about every change. The data already shown, which subscribing sends first, is
 * not announced.
 */
export function announceChanges(
  observable: { subscribe(next: () => void): { unsubscribe(): void } },
  live: LiveData,
) {
  return (update: () => void) => {
    let seen = live.current;
    const subscription = observable.subscribe(() => {
      if (seen === live.current || isEqual(seen, live.current)) {
        return;
      }

      seen = live.current;
      setTimeout(update, 0);
    });

    return () => subscription.unsubscribe();
  };
}
