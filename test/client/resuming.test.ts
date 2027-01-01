// When the client starts a subscription again, and when it stays ended.
import { afterEach, beforeEach, describe, expect, jest, test } from "bun:test";
import { CombinedError, type OperationResult } from "@urql/core";
import { GraphQLError } from "graphql";
import { makeSubject, onEnd, pipe, subscribe } from "wonka";
import { resuming } from "../../lib/ts/client/resuming";

beforeEach(() => {
  jest.useFakeTimers();
});

afterEach(() => {
  jest.useRealTimers();
});

const lost = (status?: number) =>
  new CombinedError({
    networkError: new Error("lost"),
    response: status && { status },
  });

const failed = (code?: string) =>
  new CombinedError({
    graphQLErrors: [new GraphQLError("failed", { extensions: { code } })],
  });

/**
 * A subscription whose runs the test plays.
 */
function start(isEndless = true) {
  const runs: ReturnType<typeof makeSubject<OperationResult>>[] = [];
  const seen: unknown[] = [];
  let isEnded = false;
  const { unsubscribe } = pipe(
    resuming(() => {
      const run = makeSubject<OperationResult>();
      runs.push(run);
      return run.source;
    }, isEndless),
    onEnd(() => {
      isEnded = true;
    }),
    subscribe(({ data, error }) => seen.push(error ? error.message : data)),
  );

  const send = (data: unknown) =>
    runs.at(-1)!.next({ data, hasNext: true } as any);

  /**
   * Ends the run as urql does: with a last result that repeats the data.
   */
  const end = (error?: CombinedError) => {
    const run = runs.at(-1)!;
    if (error) {
      run.next({ error, hasNext: !error.networkError } as any);
    }

    if (!error?.networkError) {
      run.next({ data: seen.at(-1), hasNext: false } as any);
    }

    run.complete();
  };

  return { runs, seen, send, end, unsubscribe, isEnded: () => isEnded };
}

describe("after a result, it starts again when", () => {
  test.each([
    ["the connection is lost", lost()],
    ["the connection is lost within a response", lost(200)],
    ["a proxy finds no server", lost(502)],
    ["there were too many requests", lost(429)],
    ["the server fails", failed("INTERNAL_SERVER_ERROR")],
    ["the server takes too long", failed("TIMEOUT")],
    ["the response just ends", undefined],
    ["the response ends while the row is missing", failed("NOT_FOUND")],
  ])("%s", (_, error) => {
    const { runs, send, end, isEnded } = start();
    send(1);
    end(error);
    jest.advanceTimersByTime(1000);
    expect([runs.length, isEnded()]).toEqual([2, false]);
  });
});

test("it starts again when there was no connection for the first result", () => {
  const { runs, seen, send, end } = start();
  end(lost());
  jest.advanceTimersByTime(1000);
  send(1);
  expect(runs).toHaveLength(2);
  expect(seen).toEqual(["[Network] lost", 1]);

  // the app's own field fails for good
  const own = start(false);
  own.end(lost());
  jest.advanceTimersByTime(60_000);
  expect([own.runs.length, own.isEnded()]).toEqual([1, true]);
});

describe("it stays ended when", () => {
  test.each([
    ["the caller lost the rights", failed("FORBIDDEN")],
    ["the caller is logged out", failed("UNAUTHENTICATED")],
    ["the server doesn't know the request any more", failed()],
    ["a proxy refuses it", lost(403)],
  ])("%s", (_, error) => {
    const { runs, send, end, isEnded } = start();
    send(1);
    end(error);
    jest.advanceTimersByTime(60_000);
    expect([runs.length, isEnded()]).toEqual([1, true]);
  });

  test("the first result fails", () => {
    const { runs, seen, end, isEnded } = start();
    end(failed("INTERNAL_SERVER_ERROR"));
    jest.advanceTimersByTime(60_000);
    expect([runs.length, isEnded()]).toEqual([1, true]);
    expect(seen[0]).toContain("failed");
  });

  test("the last subscriber leaves while it waits", () => {
    const { runs, send, end, unsubscribe } = start();
    send(1);
    end(lost());
    unsubscribe();
    jest.advanceTimersByTime(60_000);
    expect(runs).toHaveLength(1);
  });
});

test("a field of the app's own may be done or fail, but not lose its connection", () => {
  const runsAfter = (error?: CombinedError) => {
    const { runs, send, end } = start(false);
    send(1);
    end(error);
    jest.advanceTimersByTime(1000);
    return runs.length;
  };

  expect(runsAfter()).toBe(1);
  expect(runsAfter(failed("INTERNAL_SERVER_ERROR"))).toBe(1);
  expect(runsAfter(lost())).toBe(2);
});

test.each([
  ["for its age", "SUBSCRIPTION_EXPIRED"],
  ["because its tables changed", "SCHEMA_CHANGED"],
])("one the server ends %s starts again at once, unnoticed", (_, code) => {
  const { runs, seen, send, end } = start(false);
  send(1);
  end(failed(code));
  jest.advanceTimersByTime(1);
  expect(runs).toHaveLength(2);
  expect(seen).not.toContain("[GraphQL] failed");
});

test("one whose table is gone ends with what the server says about it", () => {
  const { runs, seen, send, end, isEnded } = start();
  send(1);
  end(failed("SCHEMA_CHANGED"));
  jest.advanceTimersByTime(1);
  end(failed());
  jest.advanceTimersByTime(60_000);
  expect([runs.length, isEnded()]).toEqual([2, true]);
  expect(seen).toContain("[GraphQL] failed");
});

test("an outage is reported once, and the next one again", () => {
  const { seen, send, end } = start();
  const reports = () => seen.filter((s) => String(s).includes("lost")).length;

  send(1);
  for (let attempt = 0; attempt < 4; attempt++) {
    end(lost());
    jest.advanceTimersByTime(30_000);
  }

  expect(reports()).toBe(1);
  send(2);
  end(lost());
  expect(reports()).toBe(2);
});

test("it waits longer after every failure, up to 30 seconds, and starts over after a long run", () => {
  const { runs, send, end } = start();

  /**
   * The seconds until the next run.
   */
  const wait = () => {
    const before = runs.length;
    end(lost());
    let ms = 0;
    while (runs.length === before && ms < 100_000) {
      jest.advanceTimersByTime(100);
      ms += 100;
    }

    return ms / 1000;
  };

  send(1);
  for (const longest of [1, 2, 4, 8, 16, 30, 30]) {
    const seconds = wait();
    expect(seconds).toBeGreaterThanOrEqual(longest / 2);
    expect(seconds).toBeLessThanOrEqual(longest);
  }

  send(2);
  jest.advanceTimersByTime(31_000);
  expect(wait()).toBeLessThanOrEqual(1);
});
