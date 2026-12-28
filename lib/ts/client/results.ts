// Streams of results, on top of what urql gives.

import {
  type Client,
  CombinedError,
  createRequest,
  type Exchange,
  type OperationResult,
} from "@urql/core";
import { isEqual } from "es-toolkit";
import {
  filter,
  lazy,
  make,
  map,
  onEnd,
  pipe,
  type Source,
  subscribe,
} from "wonka";

/**
 * One result of the requested field.
 */
export type Result = {
  data?: any;
  error?: CombinedError;

  /**
   * From the cache, while the API is asked for the current one.
   */
  stale?: boolean;
};

/**
 * Whether the cache had a part of the result only, with nulls for the rest.
 */
export function isPartial({ stale, operation }: OperationResult): boolean {
  return stale && operation?.context.meta?.cacheOutcome === "partial";
}

const reported = new WeakSet<object>();

/**
 * An urql exchange that gives every event of a subscription its own errors
 * only. urql's fetch exchange keeps those of an event for all later ones. Goes
 * between the cache and the fetch exchange.
 */
export const eventErrors: Exchange =
  ({ forward }) =>
  (operations) =>
    pipe(
      forward(operations),
      map((result) => {
        if (result.operation.kind !== "subscription" || !result.error) {
          return result;
        }

        const { graphQLErrors, networkError, response } = result.error;
        const own = graphQLErrors.filter((error) => !reported.has(error));
        for (const error of own) {
          reported.add(error);
        }

        const failed = networkError || own.length > 0;

        return {
          ...result,
          error: failed
            ? new CombinedError({ graphQLErrors: own, networkError, response })
            : undefined,
        };
      }),
    );

/**
 * The running subscriptions of each client, by urql's key of the operation.
 */
const running = new WeakMap<Client, Map<number, Source<OperationResult>>>();

/**
 * Runs a subscription, or joins the equal one that runs already and starts with
 * its latest result: urql itself would give the second one nothing until the
 * next event.
 */
export function joinSubscription(
  client: Client,
  operation: string,
  variables: Record<string, any>,
): Source<OperationResult> {
  const { key } = createRequest(operation, variables);

  // looked up when it starts, as the running one may have ended by then
  return lazy(() => {
    const own = running.get(client) ?? new Map();
    running.set(client, own);

    let source = own.get(key);
    if (!source) {
      source = shareLatest(
        pipe(
          renewing(() => client.subscription(operation, variables)),
          onEnd(() => own.delete(key)),
        ),
      );

      own.set(key, source);
    }

    return source;
  });
}

/**
 * Drops results whose data is deeply equal to the previously emitted one, so
 * observers are only notified when something actually changed. Errors always pass.
 * State is reset on every (re)start of the pipeline so new subscriptions still
 * receive their initial value.
 */
export function dedupeResults(source: Source<Result>): Source<Result> {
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
export function shareLatest<T>(source: Source<T>): Source<T> {
  const observers = new Set<Parameters<Parameters<typeof make<T>>[0]>[0]>();
  let latest: { value: T } | undefined;
  let running: { unsubscribe(): void } | undefined;

  // not on wonka's `share`: started again after its last sink left, that one never pulls
  const start = () => {
    let isStopped = false;
    let isPushing = false;

    const subscription = pipe(
      source,
      onEnd(() => {
        if (isStopped) {
          return;
        }

        const ended = [...observers];
        observers.clear();

        for (const observer of ended) {
          observer.complete();
        }
      }),
      subscribe((value) => {
        if (isStopped) {
          return;
        }

        latest = { value };
        isPushing = true;

        try {
          for (const observer of [...observers]) {
            observer.next(value);
          }
        } finally {
          isPushing = false;
        }
      }),
    );

    const unsubscribe = () => {
      isStopped = true;
      if (isPushing) {
        // a streamed response torn down from inside its push throws its abort
        // into nowhere, which ends a Node process
        setTimeout(() => subscription.unsubscribe(), 0);
      } else {
        subscription.unsubscribe();
      }
    };

    return { unsubscribe };
  };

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
function renewing(run: () => Source<OperationResult>): Source<OperationResult> {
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
