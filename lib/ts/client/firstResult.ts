// The promise of a request's first result.

import { CombinedError } from "@urql/core";
import { onEnd, pipe, type Source, subscribe } from "wonka";
import { patience } from "./patience";
import type { Result } from "./results";

type FirstResultOptions<T> = {
  /**
   * What the promise resolves to for the first result without an error.
   */
  read: (result: Result) => T | PromiseLike<T>;

  onSettled: () => void;

  /**
   * Whether data from the cache will do when the API stays silent.
   */
  cacheMayAnswer: () => boolean;
};

/**
 * The first current result of a request, as a promise. It asks at once.
 */
export class FirstResult<T> extends Promise<T> {
  // what `then` returns is a plain promise
  static get [Symbol.species]() {
    return Promise;
  }

  /**
   * Whether someone waits for it, so it has to go on asking.
   */
  #isAwaited = false;

  #ask = () => {};

  #release = () => {};

  static of<T>(
    source: Source<Result>,
    { read, onSettled, cacheMayAnswer }: FirstResultOptions<T>,
  ): FirstResult<T> {
    const { promise, resolve, reject } = withResolvers<T>();
    let settled = false;
    let asking: { unsubscribe(): void } | undefined;
    let last: Result | undefined;
    let impatience: ReturnType<typeof setTimeout> | undefined;

    const settle = (result: Result) => {
      settled = true;
      clearTimeout(impatience);
      onSettled();

      // let go of the request a tick later, never from inside its push: a streamed response
      // torn down while it hands over a result throws its abort into nowhere
      setTimeout(() => asking?.unsubscribe(), 0);

      if (result.error) {
        reject(result.error);
      } else {
        resolve(read(result));
      }
    };

    promise.#ask = () => {
      if (settled || asking) {
        return;
      }

      asking = { unsubscribe() {} };
      const request = pipe(
        source,
        onEnd(() => {
          // not when it was let go
          if (asking && !settled) {
            settle(last ?? { error: endedEarly() });
          }
        }),
        subscribe((result) => {
          last = result;
          if (settled) {
            return;
          }

          if (!result.stale) {
            settle(result);
            return;
          }

          // the cache's answer: the API's is on its way, or there is no
          // connection
          clearTimeout(impatience);
          impatience = setTimeout(() => {
            if (cacheMayAnswer()) {
              settle(result);
            }
          }, patience());
        }),
      );

      asking = request;
    };

    promise.#release = () => {
      const request = settled ? undefined : asking;
      if (request) {
        asking = undefined;
        clearTimeout(impatience);
        request.unsubscribe();
      }
    };

    promise.#ask();
    return promise;
  }

  // biome-ignore lint/suspicious/noThenProperty: a promise has one
  override then<A = T, B = never>(
    onResolve?: ((value: T) => A | PromiseLike<A>) | null,
    onReject?: ((reason: any) => B | PromiseLike<B>) | null,
  ): Promise<A | B> {
    this.#isAwaited = true;
    this.#ask();
    return super.then(onResolve, onReject);
  }

  /**
   * Someone subscribed: a failure reaches `onError`, so nobody has to catch the
   * promise's.
   */
  watch() {
    super.then(undefined, () => {});
  }

  /**
   * The last subscriber left. Without someone waiting for the promise, there is
   * nobody to ask for.
   */
  leave() {
    if (!this.#isAwaited) {
      this.#release();
    }
  }
}

function withResolvers<T>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason: unknown) => void;
  const promise = new FirstResult<T>((onResolve, onReject) => {
    resolve = onResolve;
    reject = onReject;
  });

  return { promise, resolve, reject };
}

const endedEarly = () =>
  new CombinedError({
    networkError: new Error("The request ended without a result"),
  });
