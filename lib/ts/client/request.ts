// Runs requests with urql. Their results come as a promise that is an
// observable too.

import type { Client, CombinedError, OperationResult } from "@urql/core";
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
import { FirstResult } from "./firstResult";
import { LiveData } from "./liveData";
import { makeOperation } from "./operation";
import { isOffline } from "./patience";
import {
  type ClientSource,
  type ExportedClient,
  type ResettableClient,
  sourceFor,
} from "./resettable";
import {
  dedupeResults,
  isPartial,
  joinSubscription,
  type Result,
  shareLatest,
} from "./results";
import { resuming } from "./resuming";
import { isNullableObject, isTwinOfQuery } from "./schemaTypes";
import { announceChanges, loadCreateSubscriber } from "./svelte";
import type { Unsubscriber } from "./types";

const createSubscriberReady = loadCreateSubscriber();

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
 * The results an observable gets each time it is started: the current one, if
 * there is one, then those of `source`.
 */
function restartable({
  current,
  source,
  onLeave,
}: {
  current: () => Result | undefined;
  source: () => Source<Result>;
  onLeave: () => void;
}): Source<Result> {
  return make((observer) => {
    // before the source, whose answer may come at once (`merge` would drop such
    // an answer)
    const shown = current();
    if (shown) {
      observer.next(shown);
    }

    const running = pipe(
      source(),
      onEnd(() => observer.complete()),
      subscribe((v) => observer.next(v)),
    );

    return () => {
      running.unsubscribe();
      onLeave();
    };
  });
}

/**
 * The observable of the results' data, which keeps `live` current.
 */
function observe(
  results: Source<Result>,
  live: LiveData,
  {
    isBoxed,
    isCurrent,
    onError,
  }: {
    isBoxed: boolean;
    isCurrent: (result: Result) => boolean;
    onError?: (error: CombinedError) => void;
  },
): Observable {
  return toObservable(
    pipe(
      results,
      dedupeResults,
      // A failed update keeps the last data. Thrown from here it would escape into whichever source
      // pushed it (a subscription transport, a network exchange) as an uncaught error, so it goes to
      // `onError` instead. The first result's error also rejects the promise.
      filter(({ error }) => {
        if (error) {
          onError?.(error);
        }

        return !error;
      }),
      (current) => shareLatest(current, isCurrent),
      map(({ data, from }) => {
        if (!isBoxed && !isObject(data)) {
          return data;
        }

        live.current = data;
        live.from = from;
        return isBoxed ? data : live.proxy();
      }),
    ),
  );
}

type FieldRequest = {
  queryName: string;
  schema: IntrospectionQuery;
  input?: Record<string, any>;
  client: Client | ResettableClient | ExportedClient;
  operationVerb?: "query" | "subscription";
  autoIncludeIdField?: string;
};

/**
 * Writes the operation of a field. Each call of the function it returns asks
 * for the results anew.
 */
function requestOf({
  operationVerb = "query",
  queryName,
  schema,
  input,
  clients,
  autoIncludeIdField,
  isTwin,
}: Omit<FieldRequest, "client"> & {
  clients: ClientSource;

  /**
   * Whether it is the subscription twin of a query.
   */
  isTwin: boolean;
}): () => Source<Result> {
  const { operationString, variables, read } = makeOperation({
    operationVerb,
    queryName,
    input,
    schema,
    autoIncludeIdField,
  });

  const listen = (client: Client): Source<OperationResult> =>
    isTwin && runsLiveQueries(client)
      ? client.query(
          operationString.replace(/^subscription/, "query"),
          variables,
          liveQueryContext,
        )
      : resuming(() => client.subscription(operationString, variables), isTwin);

  const ask = (client: Client): Source<Result> =>
    pipe(
      operationVerb === "query"
        ? client.query(operationString, variables)
        : joinSubscription(client, operationString, variables, () =>
            listen(client),
          ),
      filter((result) => !isPartial(result)),
      map(({ data, error, stale }) => ({
        data: read(data?.[queryName]),
        error,
        stale,
        from: client,
      })),
    );

  return () => clients.follow(ask);
}

/**
 * Runs a query or subscription field. Returns a promise of the first result
 * that is also an observable (and Svelte store) of every later one.
 */
export function makeGraphQLQueryRequest({
  forceReactivity,
  onError,
  client,
  ...request
}: FieldRequest & {
  forceReactivity?: boolean;

  /**
   * Receives the errors of results, which keep the last data. The first
   * result's error also rejects the promise.
   */
  onError?: (error: CombinedError) => void;
}) {
  const { schema, queryName } = request;
  const isSubscription = request.operationVerb === "subscription";
  const isTwin = isSubscription && isTwinOfQuery(schema, queryName);
  const isBoxed = isSubscription && isNullableObject(schema, queryName);
  const clients = sourceFor(client);
  const run = requestOf({ ...request, clients, isTwin });
  const isCurrent = ({ from }: Result) => from === clients.current;

  // The promise's request. Shared, so an observable started while it is still on its way joins it
  // rather than asking a second time: without a cache exchange, the observable's own query would
  // go to the network too.
  const firstRequest = shareLatest(run(), isCurrent);

  const live = new LiveData();
  let settled = false;
  let replaysCurrent = false;

  // Later, a (re)started observable asks again: a query with the client's policy, its only way to
  // refresh. A subscription joins the one that still runs, or gets the current result and what
  // follows from a new one.
  const results = restartable({
    current: () => {
      const { current: data, from } = live;
      return replaysCurrent && isCurrent({ from }) ? { data, from } : undefined;
    },
    source: () => (settled ? run() : firstRequest),
    onLeave: () => promise.leave(),
  });

  const observable = observe(results, live, {
    isBoxed,
    isCurrent,
    onError,
  });
  const subscribeable = asSubscribeable(observable, () => promise.watch());

  const subscriberReady = createSubscriberReady.then((createSubscriber) => {
    live.onRead = createSubscriber(announceChanges(observable, live));
  });

  /**
   * What awaiting gives for the first result.
   */
  const awaited = async ({ data, from }: Result) => {
    live.current = data;
    live.from = from;
    replaysCurrent = true;
    if (!isBoxed && !isObject(data)) {
      return data;
    }

    await subscriberReady;
    if (forceReactivity) {
      return subscribeable;
    }

    live.ownMembers = subscribeable;
    return isBoxed ? live.box() : live.proxy();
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

export function makeGraphQLMutationRequest({
  mutationName,
  input,
  client,
  schema,
  autoIncludeIdField,
}: {
  mutationName: string;
  input: Record<string, any>;
  client: Client | ResettableClient | ExportedClient;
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
      sourceFor(client).current.mutation(operationString, variables) as any,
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
