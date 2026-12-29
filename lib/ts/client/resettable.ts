// The urql client of a generated client, which can be replaced by an empty one.

import { Client, type ClientOptions } from "@urql/core";
import { make, onEnd, pipe, type Source, subscribe } from "wonka";

/**
 * Where a request gets its urql client from.
 */
export type ClientSource = {
  readonly current: Client;

  /**
   * The results that `run` gets from the client in use, and after a reset those
   * from the next one.
   */
  follow<T>(run: (client: Client) => Source<T>): Source<T>;
};

/**
 * Makes an urql client when it is first needed, and a fresh one after every
 * `reset`. The cache is part of the client and goes with it.
 */
export class ResettableClient implements ClientSource {
  readonly #options: ClientOptions;

  /**
   * One module may serve every visitor of a server, so there each request gets a
   * client of its own.
   */
  readonly #isForBrowser: boolean;

  readonly #restarts = new Set<{ stop(): void; start(): void }>();

  #current?: Client;

  constructor(options: ClientOptions, { isForBrowser = false } = {}) {
    this.#options = options;
    this.#isForBrowser = isForBrowser;
  }

  get current(): Client {
    this.#current ??= new Client(this.#options);
    return this.#current;
  }

  /**
   * What one request runs on.
   */
  forRequest(): ClientSource {
    // whatever is no page shares nothing: a worker misses its cache, which is
    // better than a runtime nobody thought of mixing up its visitors
    const isPage = typeof document !== "undefined";
    return this.#isForBrowser && !isPage
      ? new ResettableClient(this.#options)
      : this;
  }

  follow<T>(run: (client: Client) => Source<T>): Source<T> {
    return make((observer) => {
      let isStopping = false;
      let running: { unsubscribe(): void } | undefined;

      const request = {
        start: () => {
          running = pipe(
            run(this.current),
            onEnd(() => {
              if (!isStopping) {
                this.#restarts.delete(request);
                observer.complete();
              }
            }),
            subscribe((result) => observer.next(result)),
          );
        },
        stop: () => {
          isStopping = true;
          running?.unsubscribe();
          isStopping = false;
        },
      };

      this.#restarts.add(request);
      request.start();

      return () => {
        this.#restarts.delete(request);
        request.stop();
      };
    });
  }

  // generated clients call it
  // fallow-ignore-next-line unused-class-member
  reset(): void {
    const requests = [...this.#restarts];
    for (const request of requests) {
      request.stop();
    }

    this.#current = undefined;
    for (const request of requests) {
      // unless its subscriber left meanwhile
      if (this.#restarts.has(request)) {
        request.start();
      }
    }
  }
}

/**
 * What a request runs on, for an urql client of the app's as well.
 */
export function sourceFor(client: Client | ResettableClient): ClientSource {
  if (client instanceof ResettableClient) {
    return client.forRequest();
  }

  return { current: client, follow: (run) => run(client) };
}
