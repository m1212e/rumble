// Shares changes between server instances so subscriptions on one instance
// see writes made on another. A single instance needs none of this.

import { packChanges } from "#wasm";

/**
 * Carries change announcements between instances. `publish`
 * sends one, `subscribe` delivers the ones of every instance, its own
 * included (rumble skips those) and returns a function that stops it.
 */
export type PubSub = {
  publish(message: string): void | Promise<void>;
  subscribe(
    onMessage: (message: string) => void,
  ): (() => void) | Promise<() => void> | void;
};

const DEFAULT_CHANNEL = "rumble_changes";

/** Minimal node-postgres shapes, so `pg` stays optional. */
type PgClient = {
  query(text: string, values?: unknown[]): Promise<unknown>;
  on(
    event: "notification",
    listener: (msg: { channel: string; payload?: string }) => void,
  ): unknown;
  release?: () => void;
};
type PgPool = {
  query(text: string, values?: unknown[]): Promise<unknown>;
  connect(): Promise<PgClient>;
};

/**
 * Postgres `LISTEN`/`NOTIFY`. Takes a `pg` pool; one of its connections
 * stays reserved for listening.
 */
export function postgresPubSub(
  pool: PgPool,
  options: { channel?: string } = {},
): PubSub {
  const channel = options.channel ?? DEFAULT_CHANNEL;
  const ident = `"${channel.replaceAll('"', '""')}"`;
  return {
    async publish(message) {
      await pool.query("select pg_notify($1, $2)", [channel, message]);
    },
    async subscribe(onMessage) {
      const client = await pool.connect();
      client.on("notification", (n) => {
        if (n.channel === channel && n.payload) onMessage(n.payload);
      });
      await client.query(`listen ${ident}`);
      return () => {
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
 * Redis pub/sub (node-redis or ioredis). Pass two connections, since a
 * subscribing connection cannot publish, e.g. `subscriber: publisher.duplicate()`.
 */
export function redisPubSub(options: {
  publisher: RedisClient;
  subscriber: RedisClient;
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

/**
 * Sends this instance's change announcements to `pubsub`. Changes made
 * while a publish is under way go out together next, merged per model and
 * packed into as few messages as fit (Postgres NOTIFY carries 8000 bytes).
 */
export function batchedPublish(
  pubsub: PubSub,
  instance: string,
  onError: (message: string) => void,
) {
  let queue: string[] = [];
  let sending = false;
  const flush = async () => {
    sending = true;
    // the changes of this tick go out together
    await Promise.resolve();
    while (queue.length > 0) {
      const batch = queue;
      queue = [];
      for (const message of packChanges(instance, batch)) {
        await Promise.resolve(pubsub.publish(message)).catch((e) =>
          onError(`pubsub publish failed: ${e}`),
        );
      }
    }
    sending = false;
  };
  return (change: string) => {
    queue.push(change);
    if (!sending) void flush();
  };
}
