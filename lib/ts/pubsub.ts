// Shares changes between server instances so subscriptions on one instance
// see writes made on another. A single instance needs none of this.

import type { PubSub } from "#wasm";

const DEFAULT_CHANNEL = "rumble_changes";

type PgNotification = { channel: string; payload?: string };
type OnNotification = (notification: PgNotification) => void;
type OnError = (error: Error) => void;

/**
 * Minimal node-postgres shapes, so `pg` stays optional.
 */
type PgClient = {
  query(text: string, values?: unknown[]): Promise<unknown>;
  on(event: "notification", listener: OnNotification): unknown;
  on(event: "error", listener: OnError): unknown;
  off(event: "notification", listener: OnNotification): unknown;
  off(event: "error", listener: OnError): unknown;

  /**
   * With an error, the pool closes the connection instead of keeping it.
   */
  release?: (error?: Error) => void;
};

type PgPool = {
  query(text: string, values?: unknown[]): Promise<unknown>;
  connect(): Promise<PgClient>;
  Client?: new (
    options: unknown,
  ) => PgClient & {
    connect(): Promise<unknown>;
    end(): Promise<unknown>;
  };
  options?: unknown;
};

/**
 * Shares changes between instances over Postgres `LISTEN`/`NOTIFY`. Keeps
 * one connection of the pool for listening, and takes a new one when it breaks.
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
    async subscribe(onMessage, onLost) {
      const client = await listener(pool);
      const onNotification = (n: PgNotification) => {
        if (n.channel === channel && n.payload) {
          onMessage(n.payload);
        }
      };

      // the pool hands this connection to others, unless it is broken
      let released = false;
      const release = (error?: Error) => {
        if (released) {
          return;
        }

        released = true;
        client.release?.(error);
        client.off("error", onError);
      };

      // without a listener, a broken connection would end the process
      const onError = (error: Error) => {
        release(error);
        onLost(error);
      };

      client.on("notification", onNotification);
      client.on("error", onError);

      try {
        await client.query(`listen ${ident}`);
      } catch (error) {
        release(error as Error);
        throw error;
      }

      return async () => {
        if (!released) {
          client.off("notification", onNotification);
          await client
            .query(`unlisten ${ident}`)
            .then(() => release(), release);
        }
      };
    },
  };
}

/**
 * A connection of its own to listen on, as writes count on all of the pool's.
 */
async function listener(pool: PgPool): Promise<PgClient> {
  if (!pool.Client) {
    return pool.connect();
  }

  const client = new pool.Client(pool.options);
  await client.connect();
  client.release = () => void client.end();
  return client;
}

type OnRedisMessage = (channel: string, message: string) => void;

/**
 * node-redis (v4+), whose `subscribe` takes the listener.
 */
type NodeRedis = {
  isOpen: boolean;
  publish(channel: string, message: string): unknown;
  subscribe(
    channel: string,
    listener: (message: string, channel: string) => void,
  ): unknown;
  unsubscribe(channel: string): unknown;
};

/**
 * ioredis, which emits the messages of all channels as events.
 */
type IoRedis = {
  publish(channel: string, message: string): unknown;
  subscribe(channel: string): unknown;
  unsubscribe(channel: string): unknown;
  on(event: "message", listener: OnRedisMessage): unknown;
  off(event: "message", listener: OnRedisMessage): unknown;
};

type RedisClient = NodeRedis | IoRedis;

/**
 * Shares changes between instances over Redis pub/sub. Needs two
 * connections, since a subscribed connection cannot publish. Both clients
 * reconnect by themselves; changes made meanwhile are missed.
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
      if ("isOpen" in subscriber) {
        await subscriber.subscribe(channel, (m) => onMessage(m));
        return async () => {
          await subscriber.unsubscribe(channel);
        };
      }

      const listener: OnRedisMessage = (c, m) => c === channel && onMessage(m);
      const stop = async () => {
        subscriber.off("message", listener);
        await subscriber.unsubscribe(channel);
      };

      subscriber.on("message", listener);

      try {
        await subscriber.subscribe(channel);
      } catch (error) {
        subscriber.off("message", listener);
        throw error;
      }

      return stop;
    },
  };
}
