// The part of the client that sits in the app's urql client. It lets a live
// query, the subscription twin of a query, pass the exchanges above it as that
// query: the cache keeps its results as the query's, so they are there without a
// connection, and an exchange that answers queries (while a server renders the
// page, say) answers it, too.

import {
  type Client,
  type Exchange,
  makeOperation,
  type Operation,
  type OperationResult,
} from "@urql/core";
import type { DocumentNode, OperationTypeNode } from "graphql";
import {
  filter,
  make,
  makeSubject,
  merge,
  mergeMap,
  onEnd,
  pipe,
  type Source,
  share,
  subscribe,
  takeUntil,
  takeWhile,
} from "wonka";
import { patience } from "./patience";
import { eventErrors } from "./results";
import { resuming } from "./resuming";

const clients = new WeakSet<Client>();

/**
 * Whether the exchanges of the client include {@link rumbleExchange}.
 */
export const runsLiveQueries = (client: Client) => clients.has(client);

/**
 * The context of a query that {@link rumbleExchange} keeps up to date.
 */
export const liveQueryContext = {
  isLiveQuery: true,
  // the cache may answer first, but not alone
  requestPolicy: "cache-and-network",
} as const;

const isLiveQuery = ({ kind, context }: Operation) =>
  kind === "query" && context.isLiveQuery === true;

/**
 * What a live query needs from the exchange that runs it.
 */
type Transport = {
  client: Client;
  operations: Source<Operation>;
  results: Source<OperationResult>;
  send: (operation: Operation) => void;
};

/**
 * The urql exchange the generated client is made for. It keeps the results of
 * `client.subscribe` up to date, and gives every event of a subscription its own
 * errors only. Goes below the cache and whatever else answers queries, right
 * above the exchanges that talk to the API.
 */
export const rumbleExchange: Exchange = (input) => {
  const { client } = input;
  const ask = eventErrors(input);
  clients.add(client);

  return (incoming) => {
    const operations = share(incoming);
    const { source: requests, next: send } = makeSubject<Operation>();
    const others = filter((op: Operation) => !isLiveQuery(op))(operations);
    const results = share(ask(merge([others, requests])));

    const live = pipe(
      operations,
      filter(isLiveQuery),
      mergeMap((query) =>
        pipe(
          runLiveQuery(query, { client, operations, results, send }),
          // until it is torn down, or asked for again: by a cache that lacks a
          // part, or an app that is back online. The new run starts with the
          // current result.
          takeUntil(
            filter((op: Operation) => op.key === query.key)(operations),
          ),
        ),
      ),
    );

    const own = filter(
      ({ operation }: OperationResult) => !operation.context.isLiveRequest,
    )(results);

    return merge([own, live]);
  };
};

/**
 * The results of the subscription twin of `query`, as results of `query`.
 */
function runLiveQuery(
  query: Operation,
  transport: Transport,
): Source<OperationResult> {
  return make((observer) => {
    let isStopped = false;
    let asked: { unsubscribe(): void } | undefined;

    // `hasNext` would keep urql from passing on what the cache changes
    // meanwhile
    const answer = (result: OperationResult) =>
      observer.next({
        ...result,
        operation: query,
        stale: false,
        hasNext: false,
      });

    const askOnce = () => {
      asked = pipe(
        request(asRequest(query, "query"), transport),
        subscribe(answer),
      );
    };

    // a request over HTTP may do where a WebSocket finds no way, or fail, which
    // makes an offline cache answer
    const impatience = setTimeout(askOnce, patience());

    const stopAsking = () => {
      clearTimeout(impatience);
      asked?.unsubscribe();
    };

    const running = pipe(
      resuming(
        () => request(asRequest(query, "subscription"), transport),
        true,
      ),
      onEnd(() => {
        if (isStopped) {
          return;
        }

        // refused for good, which ends the query for its subscribers as well
        stopAsking();
        transport.client.reexecuteOperation(makeOperation("teardown", query));
      }),
      subscribe((result) => {
        stopAsking();
        answer(result);
      }),
    );

    return () => {
      isStopped = true;
      stopAsking();
      running.unsubscribe();
    };
  });
}

/**
 * Sends an operation to the exchanges below and gives its results.
 */
function request(
  operation: Operation,
  { operations, results, send }: Transport,
): Source<OperationResult> {
  return make((observer) => {
    let isStopped = false;

    const running = pipe(
      results,
      filter((result) => result.operation.key === operation.key),
      takeWhile((result) => result.hasNext, true),
      // urql's subscription exchange tears down what ended without a result
      takeUntil(
        filter((op: Operation) => op.key === operation.key)(operations),
      ),
      onEnd(() => {
        if (!isStopped) {
          observer.complete();
        }
      }),
      subscribe((result) => observer.next(result)),
    );

    send(operation);

    return () => {
      isStopped = true;
      running.unsubscribe();
      send(makeOperation("teardown", operation));
    };
  });
}

let requestCount = 0;

/**
 * The operation that asks the API for `query`. Each has a key of its own, so the
 * end of one never touches the next. urql's own keys are positive.
 */
function asRequest(query: Operation, kind: "query" | "subscription") {
  requestCount += 1;

  return makeOperation(
    kind,
    {
      key: -requestCount,
      query: withKind(query.query, kind),
      variables: query.variables,
      extensions: query.extensions,
    },
    { ...query.context, isLiveQuery: false, isLiveRequest: true },
  );
}

const withKind = (document: DocumentNode, kind: string): DocumentNode => ({
  kind: document.kind,
  definitions: document.definitions.map((definition) =>
    definition.kind === "OperationDefinition"
      ? { ...definition, operation: kind as OperationTypeNode }
      : definition,
  ),
});
