// Runs requests with urql and hands their results out: as a promise, as an
// observable, and as Svelte state.

import type { Client, CombinedError } from "@urql/core";
import { isEqual, once } from "es-toolkit";
import type { IntrospectionQuery } from "graphql";
import {
  filter,
  lazy,
  make,
  map,
  onEnd,
  pipe,
  type Source,
  share,
  subscribe,
  take,
  toObservable,
} from "wonka";
import { makeOperation } from "./operation";
import type { Unsubscriber } from "./types";

// svelte is optional: without it, nothing subscribes
let createSubscriber: typeof import("svelte/reactivity").createSubscriber =
  () => () => {};

const svelteReactivityReady: Promise<void> = import("svelte/reactivity")
  .then((m) => {
    createSubscriber = m.createSubscriber;
  })
  .catch(() => {});

/**
 * One result of the requested field.
 */
type Result = { data?: any; error?: CombinedError };

type Observable = ReturnType<typeof toObservable<any>>;

/**
 * The observable as the client hands it out: `subscribe` answers something that both is the
 * unsubscribe function (Svelte's store contract, and what the types promise) and carries
 * `unsubscribe` (the observable contract wonka's `toObservable` follows).
 */
function asSubscribeable(observable: Observable) {
  return {
    ...observable,
    subscribe(next: (value: any) => void): Unsubscriber {
      const subscription = observable.subscribe(next);
      const unsubscribe = () => subscription.unsubscribe();
      return Object.assign(unsubscribe, { unsubscribe });
    },
  };
}

/**
 * Drops results whose data is deeply equal to the previously emitted one, so
 * observers are only notified when something actually changed. Errors always pass.
 * State is reset on every (re)start of the pipeline so new subscriptions still
 * receive their initial value.
 */
function dedupeResults(source: Source<Result>): Source<Result> {
  // not `onStart`: that runs after a value the source pushes at once
  return lazy(() => {
    let hasLast = false;
    let last: unknown;

    return pipe(
      source,
      filter(({ data, error }) => {
        if (error) {
          return true;
        }

        if (hasLast && isEqual(last, data)) {
          return false;
        }

        hasLast = true;
        last = data;
        return true;
      }),
    );
  });
}

/**
 * `share`, except that a subscriber joining while the source runs gets the latest value first.
 * Plain `share` gives it nothing until the next push, so a second subscriber of a result (or
 * one that subscribes after Svelte's subscriber started the source) saw no data until it changed.
 */
function shareLatest<T>(source: Source<T>): Source<T> {
  const observers = new Set<Parameters<Parameters<typeof make<T>>[0]>[0]>();
  let latest: { value: T } | undefined;
  let running: { unsubscribe(): void } | undefined;

  // not on wonka's `share`: started again after its last sink left, that one never pulls
  const start = () =>
    pipe(
      source,
      onEnd(() => {
        const ended = [...observers];
        observers.clear();

        for (const observer of ended) {
          observer.complete();
        }
      }),
      subscribe((value) => {
        latest = { value };

        for (const observer of [...observers]) {
          observer.next(value);
        }
      }),
    );

  return make((observer) => {
    if (observers.size > 0 && latest) {
      observer.next(latest.value);
    }

    observers.add(observer);

    if (observers.size === 1) {
      latest = undefined;
      running = start();
    }

    return () => {
      if (observers.delete(observer) && observers.size === 0) {
        running?.unsubscribe();
      }
    };
  });
}

/**
 * Runs a subscription, and again whenever the server ends it for its age
 * (`maxSubscriptionLifetimeSeconds`).
 */
function renewing(run: () => Source<Result>): Source<Result> {
  return make((observer) => {
    let running: { unsubscribe(): void } | undefined;
    let renewal: ReturnType<typeof setTimeout> | undefined;
    let stopped = false;

    const start = () => {
      let expired = false;

      running = pipe(
        run(),
        onEnd(() => {
          if (stopped) {
            return;
          }

          if (expired) {
            // later: urql still counts this one as active, and would join it
            renewal = setTimeout(start, 0);
          } else {
            observer.complete();
          }
        }),
        subscribe((result) => {
          expired = !!result.error?.graphQLErrors?.some(
            (e) => e.extensions?.code === "SUBSCRIPTION_EXPIRED",
          );

          if (!expired) {
            observer.next(result);
          }
        }),
      );
    };

    start();

    return () => {
      stopped = true;
      clearTimeout(renewal);
      running?.unsubscribe();
    };
  });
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

  const request = () =>
    pipe(
      (operationVerb === "query"
        ? client.query(operationString, variables)
        : client.subscription(operationString, variables)) as Source<any>,
      map(
        ({ data, error }): Result => ({ data: read(data?.[queryName]), error }),
      ),
    );

  const run = () => (operationVerb === "query" ? request() : renewing(request));

  // The promise's request. Shared, so an observable started while it is still on its way joins it
  // rather than asking a second time: without a cache exchange, the observable's own query would
  // go to the network too. A subscription stays joinable while it runs, so subscribing right after
  // awaiting the first result keeps the one the server already serves.
  let firstResultArrived = false;
  let firstRunning = true;
  const firstRequest = pipe(
    run(),
    onEnd(() => {
      firstRunning = false;
    }),
    share,
  );

  const joinFirst = () =>
    !firstResultArrived || (operationVerb === "subscription" && firstRunning);

  // Otherwise a (re)started observable asks again: a query with the client's policy, its only way
  // to refresh, a subscription for the current result and what follows.
  // The current data comes before that, as the answer may come at once. (`merge` would drop such an
  // answer.)
  let replaysCurrent = false;
  const results = make<Result>((observer) => {
    if (replaysCurrent) {
      observer.next({ data: currentData });
    }

    const running = pipe(
      joinFirst() ? firstRequest : run(),
      onEnd(() => observer.complete()),
      subscribe((v) => observer.next(v)),
    );

    return () => running.unsubscribe();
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

  const subscribeable = asSubscribeable(observable);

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

  const promise = new Promise<any>((resolve, reject) => {
    let settled = false;
    const first = pipe(
      firstRequest,
      subscribe(({ data, error }) => {
        if (settled) {
          return;
        }

        settled = true;
        firstResultArrived = true;
        // let go of the request a tick later, never from inside its push: a streamed response
        // torn down while it hands over a result throws its abort into nowhere
        setTimeout(() => first.unsubscribe(), 0);

        if (error) {
          reject(error);
          return;
        }

        if (!isObject(data)) {
          resolve(data);
          return;
        }

        if (forceReactivity) {
          subscriberReady.then(() => resolve(subscribeable));
          return;
        }

        currentData = data;
        replaysCurrent = true;

        subscriberReady.then(() => {
          try {
            ownMembers = subscribeable;
            resolve(dataProxy());
          } catch (err) {
            reject(err);
          }
        });
      }),
    );
  });

  Object.assign(promise, subscribeable);
  return promise;
}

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
