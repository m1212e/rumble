// rumble on the shared Rust engine. This file maps the TypeScript API onto
// the engine; queries, abilities and the GraphQL schema all live in Rust.

import {
  createSetup,
  type Engine,
  provideErrorClass,
  type Session,
} from "#wasm";
import { catalogFromDrizzle, columnsFromDrizzle } from "./catalog";
import type { generateFromSchema } from "./client/generate/generate";
import { RumbleError } from "./error";
import type { RumbleOptions } from "./options";
import { announce } from "./running";
import { createRequestTools } from "./tools";
import { createTransport } from "./transport";
import type { Abilities } from "./types/abilities";
import type {
  AddField,
  AddSubscriptionField,
  CountConfig,
  ObjectConfig,
  ObjectRef,
  QueryConfig,
} from "./types/fields";
import type { CustomTypes } from "./types/graphql";
import type { FieldsOf, TableKeys } from "./types/schema";

export type {
  Cors,
  Driver,
  ErrorCode as RumbleErrorCode,
  ErrorInfo,
  GraphQLRequest,
  GraphQLResponse,
  IncludeVariables,
  Limits,
  LoggerOptions,
  McpCall,
  McpConfig,
  NormalizedAddress,
  Options,
  OtelOptions,
  PubSub,
  RestConfig,
  RumbleLogger,
  Search,
  Toggle,
  WebhookOptions,
  WebSocketPeer,
} from "#wasm";

export {
  and,
  Filter,
  normalizeEmailAddress,
  normalizePersonName,
  normalizePhoneNumber,
  not,
  or,
  parseAddressInput,
} from "#wasm";

export { RumbleError } from "./error";

export type { RumbleOptions } from "./options";

export { postgresPubSub, redisPubSub } from "./pubsub";

export { emailAddress, personName, phoneNumber, scalar } from "./scalar";

export { WEBSOCKET_PROTOCOL } from "./transport";

// what `r` is made of has to be public: TypeScript names it in the declaration
// files of apps that export `r`
export type * from "./types/abilities";
export type * from "./types/fields";
export type * from "./types/graphql";
export type * from "./types/jsonSchema";
export type * from "./types/schema";

// the errors the engine throws are the ones apps catch
provideErrorClass(RumbleError);

/**
 * Loads `@opentelemetry/api`, which only apps that trace have installed. Its
 * name is no literal, which bundlers would look up in every app.
 */
async function openTelemetry() {
  const name = "@opentelemetry/api";

  try {
    return await import(/* @vite-ignore */ /* webpackIgnore: true */ name);
  } catch (error) {
    throw new RumbleError(
      `rumble: \`otel\` needs the package ${name}: install it, or pass the module as \`otel.api\` if you bundle your app (${error})`,
    );
  }
}

type ClientOptions = Parameters<typeof generateFromSchema>[0];

/**
 * Creates a GraphQL API (plus optional REST and MCP) for your Drizzle schema.
 *
 * @example
 * ```ts
 * const r = await rumble({ db, context: (req) => ({ userId: auth(req) }) });
 * ```
 */
export async function rumble<
  DB extends { _: { relations: any } },
  Ctx extends Record<string, any> = Record<string, never>,
  Action extends string = "read" | "create" | "update" | "delete",
  Event = unknown,
>(options: RumbleOptions<DB, Ctx, Action, Event>) {
  type Tables = TableKeys<DB>;
  type App = { db: DB; context: Ctx; action: Action };
  const relations = options.db._.relations;
  if (!relations) {
    throw new RumbleError(
      "rumble: create your drizzle instance with `relations` (drizzle(..., { relations }))",
    );
  }

  const tracing = (options.otel?.enabled ?? true) && options.otel;
  const setup = await createSetup(catalogFromDrizzle(relations), options.db, {
    ...options,
    otelApi: tracing && !tracing.api ? await openTelemetry() : undefined,
    columns: columnsFromDrizzle(relations),
  });

  setup.filterRelations(relations);

  const requestTools = createRequestTools<DB, Action>(options.db, relations);

  /**
   * `config` as the engine calls it; resolvers get their parameters by name.
   *
   * Runs for every row. It is no `async` function, so the engine only waits
   * for resolvers that return a promise. A missing `resolve` stays missing,
   * so the engine refuses the field.
   */
  const field = (config: any) => ({
    ...config,
    resolve:
      config.resolve &&
      ((parent: unknown, args: unknown, context: Ctx, session: Session) =>
        config.resolve({
          ...requestTools(session),
          parent,
          args,
          context,
          isAI: session.isAI,
        })),
  });

  let engine: Engine | undefined;
  const build = () => {
    engine ??= setup.build();
    return engine;
  };

  const { execute, handle, subscribe, websocketHooks } = createTransport<
    Ctx,
    Event
  >(build, options.context);

  return {
    /**
     * Defines who may do what, per table. Nothing is allowed until you allow it.
     *
     * @example
     * ```ts
     * r.abilities.users.allow("read");
     * ```
     */
    abilities: setup.abilities() as Abilities<DB, Ctx, Action>,

    /**
     * Builds filters outside a `where` callback.
     *
     * @example
     * ```ts
     * const isAda = r.fields.users.name.eq("Ada");
     * ```
     */
    fields: setup.fields() as { [T in Tables]: FieldsOf<DB, T> },

    /**
     * Exposes a table as a GraphQL object type with its columns and relations.
     * Use the returned ref as a field `type`.
     *
     * @example
     * ```ts
     * const User = r.implementObject({ table: "users" });
     * ```
     */
    implementObject: <T extends Tables>(
      config: ObjectConfig<App, T>,
    ): ObjectRef<T> => {
      const fields = config.fields?.({ field } as any);
      return {
        table: config.table,
        name: setup.object({ ...config, fields }),
      };
    },

    /**
     * Adds a list query and a by-id query for a table, plus matching
     * subscriptions.
     *
     * @example
     * ```ts
     * r.implementQuery({ table: "posts" }); // posts(...) and post(id)
     * ```
     */
    implementQuery: <T extends Tables>(config: QueryConfig<App, T>) =>
      setup.query(config),

    /**
     * Adds a count query for a table, e.g. `postsCount(where)`.
     *
     * @example
     * ```ts
     * r.implementCount({ table: "posts" });
     * ```
     */
    implementCount: <T extends Tables>(config: CountConfig<App, T>) =>
      setup.count(config),

    /**
     * Adds a query field with your own resolver.
     *
     * @example
     * ```ts
     * r.queryField("hello", { type: "String", resolve: () => "hi" });
     * ```
     */
    queryField: ((name, config) =>
      setup.queryField(name, field(config))) as AddField<
      App,
      null,
      [name: string],
      void
    >,

    /**
     * Adds a mutation field with your own resolver.
     *
     * @example
     * ```ts
     * r.mutationField("deletePost", {
     *   type: "Boolean",
     *   args: { id: "ID" },
     *   resolve: async ({ args, guarded }) => {
     *     await guarded.posts.delete({ where: { id: args.id } });
     *     return true;
     *   },
     * });
     * ```
     */
    mutationField: ((name, config) =>
      setup.mutationField(name, field(config))) as AddField<
      App,
      null,
      [name: string],
      void,
      {
        /**
         * Offers this mutation to AI agents as an MCP tool.
         *
         * @example
         * ```ts
         * r.mutationField("deletePost", { mcp: true, ... });
         * ```
         */
        mcp?: boolean;
      }
    >,

    /**
     * Adds a subscription field whose events you produce yourself.
     *
     * @example
     * ```ts
     * r.subscriptionField("tick", {
     *   type: "Int",
     *   subscribe: async function* () {
     *     yield 1;
     *   },
     * });
     * ```
     */
    subscriptionField: ((name, config) =>
      setup.subscriptionField(name, {
        ...config,
        subscribe:
          config.subscribe &&
          ((args: any, context: Ctx, session: Session, signal: AbortSignal) =>
            config.subscribe({
              ...requestTools(session),
              args,
              context,
              isAI: session.isAI,
              signal,
            })),
      })) as AddSubscriptionField<App>,

    ...({
      enumType: (name: string, config: unknown) => setup.enumType(name, config),
      inputType: (name: string, config: unknown) =>
        setup.inputType(name, config),
      objectType: (name: string, config: unknown) =>
        setup.objectType(name, config),
    } as CustomTypes),

    /**
     * Builds the schema now instead of on the first request, to fail early.
     */
    build: () => {
      build();
    },

    /**
     * Runs a GraphQL operation in process, as the caller `context` describes.
     *
     * @example
     * ```ts
     * const { data } = await r.execute({ query: "{ users { id } }" }, ctx);
     * ```
     */
    execute,

    /**
     * Runs a subscription in process, as the caller `context` describes. Stop
     * it with `break`.
     *
     * @example
     * ```ts
     * const query = "subscription { users { id } }";
     * for await (const { data } of r.subscribe({ query }, ctx)) console.log(data);
     * ```
     */
    subscribe,

    /**
     * Serves the API over HTTP. Pass it to your server as the fetch handler.
     *
     * Pass the framework's event as second argument to read it in `context`.
     *
     * @example
     * ```ts
     * serve({ fetch: r.handle });
     * ```
     */
    handle,

    /**
     * Serves the API over WebSockets with [crossws](https://crossws.h3.dev),
     * on every runtime it supports.
     *
     * @example
     * ```ts
     * import { serve } from "crossws/server";
     *
     * serve({ fetch: r.handle, websocket: r.websocketHooks });
     * ```
     */
    websocketHooks,

    /**
     * Tells subscriptions that a table changed outside rumble, e.g. after raw
     * SQL. Prefer `updated`, `inserted` or `deleted` when you know the rows.
     *
     * @example
     * ```ts
     * r.changed("posts");
     * ```
     */
    changed: (table: Tables) => announce(() => build().changed(table)),

    /**
     * Tells subscriptions that rows were inserted outside rumble.
     */
    inserted: (table: Tables, ids: readonly unknown[]) =>
      announce(() => build().changedRows(table, "insert", ids)),

    /**
     * Tells subscriptions that rows were updated outside rumble. Pass their
     * primary keys.
     *
     * @example
     * ```ts
     * r.updated("posts", [postId]);
     * ```
     */
    updated: (table: Tables, ids: readonly unknown[]) =>
      announce(() => build().changedRows(table, "update", ids)),

    /**
     * Tells subscriptions that rows were deleted outside rumble.
     */
    deleted: (table: Tables, ids: readonly unknown[]) =>
      announce(() => build().changedRows(table, "delete", ids)),

    /**
     * Counts the running subscriptions, e.g. for a metrics gauge.
     */
    activeSubscriptions: () => build().activeSubscriptions(),

    /**
     * Counts groups of query subscriptions that share one run per change.
     */
    sharedSubscriptionGroups: () => build().sharedSubscriptionGroups(),

    /**
     * Returns the GraphQL schema as SDL text.
     */
    sdl: () => build().sdl(),

    /**
     * Returns the OpenAPI document of the REST routes (`rest` option).
     */
    openapi: () => JSON.parse(build().openapi()),

    /**
     * Generates a typed client for this API. Run it in development, e.g. on
     * server start.
     *
     * @example
     * ```ts
     * await r.clientCreator({ outputPath: "./src/generated", apiUrl });
     * ```
     */
    clientCreator: async (
      config: Omit<ClientOptions, "schema" | "primaryKeys">,
    ) => {
      if (globalThis.process?.env?.NODE_ENV !== "development") {
        console.warn(
          `Running rumble client generation in non development mode. Are you sure this is correct? Called with arguments: ${JSON.stringify(config)}`,
        );
      }

      const [{ buildSchema }, { generateFromSchema }] = await Promise.all([
        import("graphql"),
        import("./client/generate/generate"),
      ]);

      await generateFromSchema({
        ...config,
        schema: buildSchema(build().sdl()),
        primaryKeys: JSON.parse(build().primaryKeys()),
      });
    },

    /**
     * Stops listening to `pubsub`. Call it before closing its connections.
     */
    close: async () => {
      await engine?.close();
    },
  };
}

export type Rumble = Awaited<ReturnType<typeof rumble>>;
