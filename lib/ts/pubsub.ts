// Shares changes between server instances so subscriptions on one instance
// see writes made on another. A single instance needs none of this.

/**
 * Shares changes between server instances, so subscriptions see writes made
 * on any instance. Use `postgresPubSub` or `redisPubSub`, or implement it
 * for another broker.
 *
 * `subscribe` returns a function that stops listening.
 */
export type PubSub = {
  publish(message: string): void | Promise<void>;
  subscribe(
    onMessage: (message: string) => void,
  ): (() => void) | Promise<() => void> | void;
};

const DEFAULT_CHANNEL = "rumble_changes";

type PgNotification = { channel: string; payload?: string };

/** Minimal node-postgres shapes, so `pg` stays optional. */
type PgClient = {
  query(text: string, values?: unknown[]): Promise<unknown>;
  on(event: "notification", listener: (msg: PgNotification) => void): unknown;
  off(event: "notification", listener: (msg: PgNotification) => void): unknown;
  release?: () => void;
};

type PgPool = {
  query(text: string, values?: unknown[]): Promise<unknown>;
  connect(): Promise<PgClient>;
};

/**
 * Shares changes between instances over Postgres `LISTEN`/`NOTIFY`. Keeps
 * one connection of the pool for listening.
 *
 * @example
 * ```ts
 * const r = await rumble({ db, pubsub: postgresPubSub(pool) });
 * ```
 */
export function postgresPubSub(
  pool: PgPool,
  options: {
    /**
     * The channel to share changes on. Use the same one on every instance.
     *
     * @default "rumble_changes"
     */
    channel?: string;
  } = {},
): PubSub {
  const channel = options.channel ?? DEFAULT_CHANNEL;
  const ident = `"${channel.replaceAll('"', '""')}"`;

  return {
    async publish(message) {
      await pool.query("select pg_notify($1, $2)", [channel, message]);
    },
    async subscribe(onMessage) {
      const client = await pool.connect();
      const listener = (n: PgNotification) => {
        if (n.channel === channel && n.payload) {
          onMessage(n.payload);
        }
      };

      client.on("notification", listener);
      await client.query(`listen ${ident}`);

      return () => {
        // the pool hands this connection to others
        client.off("notification", listener);
        client.query(`unlisten ${ident}`).finally(() => client.release?.());
      };
    },
  };
}

/** node-redis (v4+) or ioredis clients. */
type RedisClient = {
  publish(channel: string, message: string): unknown;
  subscribe(
    channel: string,
    listener?: (message: string, channel: string) => void,
  ): unknown;
  unsubscribe(channel: string): unknown;
  on?: (
    event: "message",
    listener: (channel: string, message: string) => void,
  ) => unknown;
};

/**
 * Shares changes between instances over Redis pub/sub. Needs two
 * connections, since a subscribed connection cannot publish.
 *
 * @example
 * ```ts
 * const pubsub = redisPubSub({ publisher, subscriber: publisher.duplicate() });
 * ```
 */
export function redisPubSub(options: {
  publisher: RedisClient;
  subscriber: RedisClient;

  /**
   * The channel to share changes on. Use the same one on every instance.
   *
   * @default "rumble_changes"
   */
  channel?: string;
}): PubSub {
  const channel = options.channel ?? DEFAULT_CHANNEL;
  const { publisher, subscriber } = options;

  return {
    async publish(message) {
      await publisher.publish(channel, message);
    },
    async subscribe(onMessage) {
      // node-redis takes a listener, ioredis emits "message" events
      if ("isOpen" in subscriber || typeof subscriber.on !== "function") {
        await subscriber.subscribe(channel, (m) => onMessage(m));
      } else {
        subscriber.on("message", (c, m) => c === channel && onMessage(m));
        await subscriber.subscribe(channel);
      }

      return () => {
        subscriber.unsubscribe(channel);
      };
    },
  };
}
