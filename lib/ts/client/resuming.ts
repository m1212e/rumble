// Starts subscriptions again that ended although they shouldn't have.

import type { CombinedError, OperationResult } from "@urql/core";
import { make, onEnd, pipe, type Source, subscribe } from "wonka";

/**
 * The codes the server ends a working subscription with: it got too old, or the
 * tables it reads changed. The client only has to subscribe again.
 */
const RENEWED = new Set(["SUBSCRIPTION_EXPIRED", "SCHEMA_CHANGED"]);

/**
 * The codes of failures that may be over soon, such as a database that
 * restarts. Asking again doesn't help with others, like missing rights.
 */
const PASSING = new Set([...RENEWED, "INTERNAL_SERVER_ERROR", "TIMEOUT"]);

const SHORTEST_WAIT = 1000;
const LONGEST_WAIT = 30_000;

/**
 * Runs a subscription, and again when it ends too early: when the server ends
 * it for its age (`maxSubscriptionLifetimeSeconds`) or because its tables
 * changed, when the connection is lost, and once it had a result also when the
 * server fails. The new run starts with the current result, so nothing is missed.
 *
 * `isEndless`: the server never completes it by itself, so any end without a
 * reason is a lost connection. A field of the app's own may be done, or have
 * failed on purpose.
 */
export function resuming(
  run: () => Source<OperationResult>,
  isEndless: boolean,
): Source<OperationResult> {
  return make((observer) => {
    let running: { unsubscribe(): void } | undefined;
    let next: ReturnType<typeof setTimeout> | undefined;
    let isStopped = false;
    let hadResult = false;

    // since the last result
    let isReported = false;
    let isRetrying = false;
    let failures = 0;

    const start = () => {
      const startedAt = Date.now();
      let error: CombinedError | undefined;

      const end = () => {
        if (isStopped) {
          return;
        }

        if (isToRenew(error)) {
          // later: urql still counts this one as active, and would join it
          next = setTimeout(start, 0);
          return;
        }

        if (!isInterrupted(error, isEndless, hadResult)) {
          observer.complete();
          return;
        }

        if (Date.now() - startedAt > LONGEST_WAIT) {
          failures = 0;
        }

        next = setTimeout(start, waitAfter(failures));
        failures += 1;
        isRetrying = true;
      };

      running = pipe(
        run(),
        onEnd(end),
        subscribe((result) => {
          // urql's last result repeats the one before, without its error
          if (error && !result.error && result.hasNext === false) {
            return;
          }

          error = result.error;

          if (isToRenew(result.error)) {
            return;
          }

          if (!result.error) {
            hadResult = true;
            isReported = false;
            isRetrying = false;
          } else if (isInterrupted(result.error, isEndless, hadResult)) {
            // once, not for every attempt
            if (isReported && isRetrying) {
              return;
            }

            isReported = true;
          }

          observer.next(result);
        }),
      );
    };

    start();

    return () => {
      isStopped = true;
      clearTimeout(next);
      running?.unsubscribe();
    };
  });
}

const codesOf = (error: CombinedError | undefined) =>
  error?.graphQLErrors?.map((e) => e.extensions?.code) ?? [];

const isToRenew = (error: CombinedError | undefined) =>
  codesOf(error).some((code) => RENEWED.has(code as string));

/**
 * Whether a subscription that ended after `error`, if there was one, is worth
 * another try.
 */
function isInterrupted(
  error: CombinedError | undefined,
  isEndless: boolean,
  hadResult: boolean,
) {
  if (error?.networkError) {
    return (hadResult || isEndless) && !isRefusal(error.response?.status);
  }

  if (!isEndless || !hadResult) {
    return false;
  }

  // a single query without its row goes on until there is one
  const codes = codesOf(error).filter((code) => code !== "NOT_FOUND");
  return codes.every((code) => PASSING.has(code as string));
}

/**
 * The server, or a proxy before it, answered that it doesn't want the request.
 */
function isRefusal(status: number | undefined) {
  return (
    !!status && status >= 400 && status < 500 && ![408, 429].includes(status)
  );
}

/**
 * Twice as long after every failure. Partly random, so not all clients come
 * back at the same moment after a restart.
 */
function waitAfter(failures: number) {
  const longest = Math.min(SHORTEST_WAIT * 2 ** failures, LONGEST_WAIT);
  return longest * (0.5 + Math.random() / 2);
}
