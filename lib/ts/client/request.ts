// Runs requests with urql and hands their results out: as a promise, as an
// observable, and as Svelte state.

import { type Client, CombinedError, type OperationResult } from "@urql/core";
import { isEqual, once } from "es-toolkit";
import type { IntrospectionQuery } from "graphql";
import {
  filter,
  make,
  map,
  onEnd,
  pipe,
  type Source,
  subscribe,
  take,
  toObservable,
} from "wonka";
import { liveQueryContext, runsLiveQueries } from "./exchange";
import { isTwinOfQuery, makeOperation } from "./operation";
import { isOffline, patience } from "./patience";
import {
  dedupeResults,
  isPartial,
  joinSubscription,
  type Result,
  shareLatest,
} from "./results";
import { resuming } from "./resuming";
import type { Unsubscriber } from "./types";

// svelte is optional: without it, nothing subscribes
let createSubscriber: typeof import("svelte/reactivity").createSubscriber =
  () => () => {};

const svelteReactivityReady: Promise<void> = import("svelte/reactivity")
  .then((m) => {
    createSubscriber = m.createSubscriber;
  })
  .catch(() => {});

type Observable = ReturnType<typeof toObservable<any>>;

/**
 * The observable as the client hands it out: `subscribe` answers something that both is the
 * unsubscribe function (Svelte's store contract, and what the types promise) and carries
 * `unsubscribe` (the observable contract wonka's `toObservable` follows).
 */
function asSubscribeable(observable: Observable, onSubscribe = () => {}) {
  return {
    ...observable,
    subscribe(next: (value: any) => void): Unsubscriber {
      onSubscribe();
      const subscription = observable.subscribe(next);
      const unsubscribe = () => subscription.unsubscribe();
      return Object.assign(unsubscribe, { unsubscribe });
    },
  };
}

/**
 * Whether a result is an object or list, which can carry `subscribe` itself.
 */
function isObject(data: unknown): data is object {
  return typeof data === "object" && data !== null && !(data instanceof Date);
}

/**
 * Runs a query or subscription field. Returns a promise of the first result
 * that is also an observable (and Svelte store) of every later one.
 */
export function makeGraphQLQueryRequest({
  queryName,
  schema,
  input,
  client,
  operationVerb = "query",
  forceReactivity,
  autoIncludeIdField,
  onError,
}: {
  queryName: string;
  schema: IntrospectionQuery;
  input?: Record<string, any>;
  client: Client;
  operationVerb?: "query" | "subscription";
  forceReactivity?: boolean;
  autoIncludeIdField?: string;

  /**
   * Receives the errors of results, which keep the last data. The first
   * result's error also rejects the promise.
   */
  onError?: (error: CombinedError) => void;
}) {
  let currentData: any;
  // `subscribe` and the observable symbol, served by the proxy itself: assigned onto the data, they
  // went with it at the first update, which replaces `currentData`
  let ownMembers: Record<PropertyKey, unknown> = {};
  const dataProxy = once(
    () =>
      new Proxy(currentData, {
        get(_target, prop, receiver) {
          if (Object.hasOwn(ownMembers, prop)) {
            return ownMembers[prop];
          }

          svelteSubscriber();

          const val = Reflect.get(currentData, prop, receiver);
          if (typeof val === "function") {
            return val.bind(currentData);
          }

          return val;
        },
      }),
  );

  let svelteSubscriber: () => void = () => {};

  const { operationString, variables, read } = makeOperation({
    operationVerb,
    queryName,
    input,
    schema,
    autoIncludeIdField,
  });

  const isTwin =
    operationVerb === "subscription" && isTwinOfQuery(schema, queryName);

  const listen = (): Source<OperationResult> =>
    isTwin && runsLiveQueries(client)
      ? client.query(
          operationString.replace(/^subscription/, "query"),
          variables,
          liveQueryContext,
        )
      : resuming(() => client.subscription(operationString, variables), isTwin);

  const run = (): Source<Result> =>
    pipe(
      operationVerb === "query"
        ? client.query(operationString, variables)
        : joinSubscription(client, operationString, variables, listen),
      filter((result) => !isPartial(result)),
      map(({ data, error, stale }) => ({
        data: read(data?.[queryName]),
        error,
        stale,
      })),
    );

  // The promise's request. Shared, so an observable started while it is still on its way joins it
  // rather than asking a second time: without a cache exchange, the observable's own query would
  // go to the network too.
  const firstRequest = shareLatest(run());

  // Later, a (re)started observable asks again: a query with the client's policy, its only way to
  // refresh. A subscription joins the one that still runs, or gets the current result and what
  // follows from a new one.
  // The current data comes before that, as the answer may come at once. (`merge` would drop such an
  // answer.)
  let settled = false;
  let replaysCurrent = false;
  const results = make<Result>((observer) => {
    if (replaysCurrent) {
      observer.next({ data: currentData });
    }

    const running = pipe(
      settled ? run() : firstRequest,
      onEnd(() => observer.complete()),
      subscribe((v) => observer.next(v)),
    );

    return () => {
      running.unsubscribe();
      promise.leave();
    };
  });

  const observable = toObservable(
    pipe(
      results,
      dedupeResults,
      // A failed update keeps the last data. Thrown from here it would escape into whichever source
      // pushed it (a subscription transport, a network exchange) as an uncaught error, so it goes to
      // `onError` instead. The first result's error rejects the promise below.
      filter(({ error }) => {
        if (error) {
          onError?.(error);
        }

        return !error;
      }),
      shareLatest,
      map(({ data }) => {
        if (!isObject(data)) {
          return data;
        }

        currentData = data;
        return dataProxy();
      }),
    ),
  );

  const subscribeable = asSubscribeable(observable, () => promise.watch());

  const subscriberReady = svelteReactivityReady.then(() => {
    svelteSubscriber = createSubscriber((update) => {
      let seen = currentData;
      const unsub = observable.subscribe(() => {
        if (seen === currentData || isEqual(seen, currentData)) {
          return;
        }

        seen = currentData;
        setTimeout(update, 0);
      });

      return () => unsub.unsubscribe();
    });
  });

  /**
   * What awaiting gives for the first data.
   */
  const awaited = async (data: any) => {
    currentData = data;
    replaysCurrent = true;
    if (!isObject(data)) {
      return data;
    }

    await subscriberReady;
    if (forceReactivity) {
      return subscribeable;
    }

    ownMembers = subscribeable;
    return dataProxy();
  };

  const promise = FirstResult.of(firstRequest, {
    read: awaited,
    onSettled: () => {
      settled = true;
    },
    // a live query goes on to the current data, a plain one has no second chance
    cacheMayAnswer: () => isTwin || isOffline(),
  });

  return Object.assign(promise, subscribeable);
}

type FirstResultOptions<T> = {
  /**
   * What the promise resolves to for the first data.
   */
  read: (data: any) => T | PromiseLike<T>;

  onSettled: () => void;

  /**
   * Whether data from the cache will do when the API stays silent.
   */
  cacheMayAnswer: () => boolean;
};

/**
 * The first current result of a request, as a promise. It asks at once.
 */
class FirstResult<T> extends Promise<T> {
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

    const settle = ({ data, error }: Result) => {
      settled = true;
      clearTimeout(impatience);
      onSettled();

      // let go of the request a tick later, never from inside its push: a streamed response
      // torn down while it hands over a result throws its abort into nowhere
      setTimeout(() => asking?.unsubscribe(), 0);

      if (error) {
        reject(error);
      } else {
        resolve(read(data));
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

export function makeGraphQLMutationRequest({
  mutationName,
  input,
  client,
  schema,
  autoIncludeIdField,
}: {
  mutationName: string;
  input: Record<string, any>;
  client: Client;
  schema: IntrospectionQuery;
  autoIncludeIdField?: string;
}) {
  const { operationString, variables, read } = makeOperation({
    operationVerb: "mutation",
    queryName: mutationName,
    input,
    schema,
    autoIncludeIdField,
  });

  const promise = new Promise<any>((resolve, reject) => {
    pipe(
      client.mutation(operationString, variables) as any,
      take(1),
      subscribe((v: any) => {
        if (v.error) {
          reject(v.error);
          return;
        }

        resolve(read(v.data?.[mutationName]));
      }),
    );
  });

  // the promise's result: asking the client again would run the mutation again
  const observable = toObservable(
    make<any>((observer) => {
      promise.then(
        (data) => {
          observer.next(data);
          observer.complete();
        },
        // the promise rejects with it
        () => observer.complete(),
      );

      return () => {};
    }),
  );

  Object.assign(promise, asSubscribeable(observable));
  return promise;
}
