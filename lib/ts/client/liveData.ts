// The data of a request that stays current while the app holds on to it.

import type { Client } from "@urql/core";
import { once } from "es-toolkit";

/**
 * The latest data of a request, and what the app holds to read it: a proxy of
 * the data, or a box around it when it may be null.
 */
export class LiveData {
  current: any;

  /**
   * The client that got it.
   */
  from?: Client;

  /**
   * `subscribe` and the observable symbol, which the proxy serves itself:
   * assigned onto the data, they would go with it at the next update.
   */
  ownMembers: Record<PropertyKey, unknown> = {};

  /**
   * Runs whenever the data is read.
   */
  onRead: () => void = () => {};

  /**
   * The data under `current`, as a proxy can't become null. The data is no
   * proxy, so Svelte sees each change of it.
   */
  readonly box = once(() => {
    const read = () => {
      this.onRead();
      return this.current;
    };

    return {
      get current() {
        return read();
      },
      ...this.ownMembers,
    };
  });

  /**
   * Made for the first data, which has to be there by then.
   */
  readonly proxy = once(
    () =>
      new Proxy(this.current, {
        get: (_target, prop, receiver) => {
          if (Object.hasOwn(this.ownMembers, prop)) {
            return this.ownMembers[prop];
          }

          this.onRead();

          const val = Reflect.get(this.current, prop, receiver);
          return typeof val === "function" ? val.bind(this.current) : val;
        },
      }),
  );
}
