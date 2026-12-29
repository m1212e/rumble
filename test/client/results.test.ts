// The streams that the results of the client go through.
import { describe, expect, test } from "bun:test";
import { CombinedError, type OperationResult } from "@urql/core";
import { GraphQLError } from "graphql";
import { make, makeSubject, pipe, subscribe } from "wonka";
import { eventErrors, shareLatest } from "../../lib/ts/client/results";

describe("eventErrors", () => {
  /**
   * The messages that arrive for results with these errors, in order.
   */
  function through(kind: "query" | "subscription", results: GraphQLError[][]) {
    const { source, next } = makeSubject<OperationResult>();
    const seen: string[][] = [];
    const exchange = eventErrors({ forward: () => source } as any);
    pipe(
      exchange(source as any),
      subscribe(({ error }) => {
        seen.push(error?.graphQLErrors.map((e) => e.message) ?? []);
      }),
    );

    for (const graphQLErrors of results) {
      const error = new CombinedError({ graphQLErrors });
      next({ operation: { kind }, error } as any);
    }

    return seen;
  }

  // urql hands over the errors of earlier events again with every later one
  const lost = new GraphQLError("lost");
  const refused = new GraphQLError("refused");

  test("gives every event of a subscription its own errors", () => {
    const events = [[lost], [lost], [lost, refused]];
    expect(through("subscription", events)).toEqual([
      ["lost"],
      [],
      ["refused"],
    ]);
  });

  test("leaves the errors of queries alone", () => {
    expect(through("query", [[lost], [lost]])).toEqual([["lost"], ["lost"]]);
  });

  test("passes a failed connection on, each time", () => {
    const { source, next } = makeSubject<OperationResult>();
    const seen: (string | undefined)[] = [];
    pipe(
      eventErrors({ forward: () => source } as any)(source as any),
      subscribe(({ error }) => seen.push(error?.networkError?.message)),
    );

    const error = new CombinedError({ networkError: new Error("offline") });
    const result = { operation: { kind: "subscription" }, error } as any;
    next(result);
    next(result);
    expect(seen).toEqual(["offline", "offline"]);
  });
});

describe("shareLatest", () => {
  function shared() {
    const runs: ReturnType<typeof makeSubject<number>>[] = [];
    const source = shareLatest<number>((sink) => {
      const run = makeSubject<number>();
      runs.push(run);
      run.source(sink);
    });

    const listen = () => {
      const seen: number[] = [];
      const { unsubscribe } = pipe(
        source,
        subscribe((value) => seen.push(value)),
      );
      return { seen, unsubscribe };
    };

    return { runs, listen };
  }

  test("runs the source once, and gives who joins the latest value", () => {
    const { runs, listen } = shared();
    const first = listen();
    runs[0]!.next(1);
    runs[0]!.next(2);

    const second = listen();
    runs[0]!.next(3);
    expect(first.seen).toEqual([1, 2, 3]);
    expect(second.seen).toEqual([2, 3]);
    expect(runs).toHaveLength(1);
  });

  test("starts anew after everyone left, without the old value", () => {
    const { runs, listen } = shared();
    const first = listen();
    runs[0]!.next(1);
    first.unsubscribe();

    const again = listen();
    const joined = listen();
    expect(runs).toHaveLength(2);
    expect([again.seen, joined.seen]).toEqual([[], []]);
    runs[1]!.next(2);
    expect([again.seen, joined.seen]).toEqual([[2], [2]]);
  });

  // urql cancels a streamed response when its last subscriber leaves. From
  // inside of a push, that fails where nobody can catch it
  test("ends the source after the value is handed out, when left while getting it", async () => {
    let isPushing = false;
    const endedWhilePushing: boolean[] = [];
    let push!: (value: number) => void;
    const source = shareLatest<number>(
      make((observer) => {
        push = (value) => {
          isPushing = true;
          observer.next(value);
          isPushing = false;
        };

        return () => endedWhilePushing.push(isPushing);
      }),
    );

    const seen: number[] = [];
    const listener = pipe(
      source,
      subscribe((value) => {
        seen.push(value);
        listener.unsubscribe();
      }),
    );

    push(1);
    // its end is still to come
    push(2);
    await new Promise((resolve) => setTimeout(resolve, 5));
    expect(seen).toEqual([1]);
    expect(endedWhilePushing).toEqual([false]);
  });

  test("starts anew after the source ended", () => {
    const { runs, listen } = shared();
    listen();
    runs[0]!.next(1);
    runs[0]!.complete();

    const again = listen();
    expect(runs).toHaveLength(2);
    runs[1]!.next(2);
    expect(again.seen).toEqual([2]);
  });
});
