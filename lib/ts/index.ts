// rumble on the shared Rust engine. This file maps the TypeScript API onto
// the engine; queries, abilities and the GraphQL schema all live in Rust.

import {
  createSetup,
  type Engine,
  provideErrorClass,
  type Session,
} from "#wasm";
import { catalogFromDrizzle } from "./catalog";
import type { generateFromSchema } from "./client/generate/generate";
import { RumbleError } from "./error";
import type { RumbleOptions } from "./options";
import { applyRelationFilters } from "./relationFilters";
import { telemetryHooks } from "./telemetry";
import { createRequestTools } from "./tools";
import { createTransport } from "./transport";
import type {
  Abilities,
  ArgsOf,
  CustomTypes,
  FieldConfig,
  FieldsOf,
  FieldType,
  InputDefs,
  MutationFieldConfig,
  NoArgs,
  ObjectField,
  ObjectFieldBuilder,
  ObjectRef,
  ResolverResult,
  RowOf,
  SubscriptionFieldConfig,
  TableKeys,
} from "./types";

export type {
  Cors,
  ErrorCode as RumbleErrorCode,
  ErrorInfo,
  Limits,
  McpCall,
  McpConfig,
  NormalizedAddress,
  Options,
  PubSub,
  RestConfig,
  Search,
  Toggle,
  WebhookOptions,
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

export type {
  IncludeVariables,
  LoggerOptions,
  OtelOptions,
  RumbleLogger,
} from "./telemetry";

export {
  type GraphQLRequest,
  type GraphQLResponse,
  WEBSOCKET_PROTOCOL,
} from "./transport";

export type * from "./types";

// the errors the engine throws are the ones apps catch
provideErrorClass(RumbleError);

const DEFAULT_ACTIONS = ["read", "create", "update", "delete"] as const;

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
  Action extends string = (typeof DEFAULT_ACTIONS)[number],
  Event = unknown,
>(options: RumbleOptions<DB, Ctx, Action, Event>) {
  type Tables = TableKeys<DB>;
  const relations = options.db._.relations;
  if (!relations) {
    throw new RumbleError(
      "rumble: create your drizzle instance with `relations` (drizzle(..., { relations }))",
    );
  }

  const catalog = catalogFromDrizzle(relations);
  const setup = await createSetup(catalog, options.db, {
    ...options,
    telemetry: await telemetryHooks(options.otel, options.logger),
  });

  applyRelationFilters(setup, relations);

  let engine: Engine | undefined;

  // Rust does not know the schema, so `Abilities` types what it returns
  const abilities: Abilities<DB, Ctx, Action> = new Proxy(
    Object.fromEntries(
      catalog.models.map(({ name }) => [name, setup.abilities(name)]),
    ),
    {
      get(rules, table) {
        if (typeof table !== "string" || table in rules) {
          return rules[table as string];
        }

        throw new RumbleError(`rumble: unknown table "${table}"`);
      },
    },
  ) as any;

  const requestTools = createRequestTools<DB, Action>(
    options.db,
    relations,
    setup,
  );

  /**
   * `config` as the engine calls it; resolvers get their parameters by name.
   */
  const field = (config: any) => ({
    ...config,
    resolve: async (
      parent: unknown,
      args: unknown,
      context: Ctx,
      session: Session,
    ) => config.resolve({ ...requestTools(session), parent, args, context }),
  });

  function implementObject<T extends Tables>(config: {
    table: T;

    /**
     * Names the GraphQL type, e.g. `"Author"`.
     *
     * @default the singular of the table name, e.g. `"Person"` for `people`
     */
    refName?: string;

    /**
     * Adds your own fields. `parent` in `resolve` is the row.
     *
     * @example
     * ```ts
     * fields: (t) => ({
     *   name: t.field({ type: "String", resolve: ({ parent: u }) => u.name }),
     * }),
     * ```
     */
    fields?: (
      t: ObjectFieldBuilder<RowOf<DB, T>, Ctx, DB, Action>,
    ) => Record<string, ObjectField<RowOf<DB, T>>>;

    /**
     * Picks the columns fuzzy `search` looks at, or turns it off with `false`.
     *
     * @default all text columns
     */
    search?: false | { columns: readonly (keyof RowOf<DB, T> & string)[] };
  }): ObjectRef<T> {
    const name = setup.object({
      ...config,
      fields: config.fields?.({ field } as any),
    });

    return { table: config.table, name };
  }

  function implementQuery<T extends Tables>(config: {
    table: T;

    /**
     * Renames the list query.
     */
    listName?: string;

    /**
     * Renames the by-id query.
     */
    singleName?: string;

    /**
     * The ability action the list query checks.
     *
     * @default "read"
     */
    listAction?: Action;

    /**
     * The ability action the by-id query checks.
     *
     * @default "read"
     */
    readAction?: Action;
  }) {
    setup.query(config);
  }

  function implementCount<T extends Tables>(config: {
    table: T;

    /**
     * Renames the query.
     */
    name?: string;

    /**
     * Decides per request whether the caller may count at all.
     */
    isAllowed?: (ctx: Ctx) => boolean | Promise<boolean>;

    /**
     * The ability action whose rows are counted.
     *
     * @default "read"
     */
    listAction?: Action;
  }) {
    setup.count(config);
  }

  function queryField<
    const A extends InputDefs = NoArgs,
    const S extends FieldType = FieldType,
    N extends boolean = false,
    const R extends ResolverResult<DB, NoInfer<S>, NoInfer<N>> = ResolverResult<
      DB,
      S,
      N
    >,
  >(name: string, config: FieldConfig<null, A, S, Ctx, DB, Action, N, R>) {
    setup.queryField(name, field(config));
  }

  function subscriptionField<
    const A extends InputDefs = NoArgs,
    const S extends FieldType = FieldType,
    N extends boolean = false,
  >(name: string, config: SubscriptionFieldConfig<A, S, Ctx, DB, Action, N>) {
    setup.subscriptionField(name, {
      ...config,
      subscribe: (
        args: ArgsOf<A>,
        ctx: Ctx,
        session: Session,
        signal: AbortSignal,
      ) =>
        config.subscribe({
          ...requestTools(session),
          args,
          context: ctx,
          signal,
        }),
    });
  }

  function mutationField<
    const A extends InputDefs = NoArgs,
    const S extends FieldType = FieldType,
    N extends boolean = false,
    const R extends ResolverResult<DB, NoInfer<S>, NoInfer<N>> = ResolverResult<
      DB,
      S,
      N
    >,
  >(name: string, config: MutationFieldConfig<A, S, Ctx, DB, Action, N, R>) {
    setup.mutationField(name, field(config));
  }

  const customTypes = {
    scalar: (name: string, config: unknown) => setup.scalar(name, config),
    enumType: (name: string, config: unknown) => setup.enumType(name, config),
    inputType: (name: string, config: unknown) => setup.inputType(name, config),
    objectType: (name: string, config: unknown) =>
      setup.objectType(name, config),
  } as CustomTypes;

  const build = () => {
    engine ??= setup.build();
    return engine;
  };

  const { execute, handle, subscribe, websocketHooks } = createTransport<
    Ctx,
    Event
  >(build, options.context);

  async function clientCreator(
    config: Omit<ClientOptions, "schema" | "rumbleImportPath"> & {
      /**
       * Where the generated code imports the client runtime from.
       *
       * @default "@m1212e/rumble/client"
       */
      rumbleImportPath?: string;
    },
  ) {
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
      rumbleImportPath: "@m1212e/rumble/client",
      ...config,
      schema: buildSchema(build().sdl()),
    });
  }

  return {
    /**
     * Defines who may do what, per table. Nothing is allowed until you allow it.
     *
     * @example
     * ```ts
     * r.abilities.users.allow("read");
     * ```
     */
    abilities,

    /**
     * Builds filters outside a `where` callback.
     *
     * @example
     * ```ts
     * const isAda = r.fields.users.name.eq("Ada");
     * ```
     */
    fields: new Proxy({} as any, {
      get: (_, t: string) => setup.fields(t),
    }) as {
      [T in Tables]: FieldsOf<DB, T>;
    },

    /**
     * Exposes a table as a GraphQL object type with its columns and relations.
     * Use the returned ref as a field `type`.
     *
     * @example
     * ```ts
     * const User = r.implementObject({ table: "users" });
     * ```
     */
    implementObject,

    /**
     * Adds a list query and a by-id query for a table, plus matching
     * subscriptions.
     *
     * @example
     * ```ts
     * r.implementQuery({ table: "posts" }); // posts(...) and post(id)
     * ```
     */
    implementQuery,

    /**
     * Adds a count query for a table, e.g. `postsCount(where)`.
     *
     * @example
     * ```ts
     * r.implementCount({ table: "posts" });
     * ```
     */
    implementCount,

    /**
     * Adds a query field with your own resolver.
     *
     * @example
     * ```ts
     * r.queryField("hello", { type: "String", resolve: () => "hi" });
     * ```
     */
    queryField,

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
    mutationField,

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
    subscriptionField,
    ...customTypes,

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
     * Generates a typed client for this API. Run it in development, e.g. on
     * server start.
     *
     * @example
     * ```ts
     * await r.clientCreator({ outputPath: "./src/generated", apiUrl });
     * ```
     */
    clientCreator,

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
    changed: (table: Tables) => build().changed(table),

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
      build().changedRows(table, "update", ids),

    /**
     * Counts the running subscriptions, e.g. for a metrics gauge.
     */
    activeSubscriptions: () => build().activeSubscriptions(),

    /**
     * Counts groups of query subscriptions that share one run per change.
     */
    sharedSubscriptionGroups: () => build().sharedSubscriptionGroups(),

    /**
     * Tells subscriptions that rows were inserted outside rumble.
     */
    inserted: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "insert", ids),

    /**
     * Tells subscriptions that rows were deleted outside rumble.
     */
    deleted: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "delete", ids),

    /**
     * Returns the GraphQL schema as SDL text.
     */
    sdl: () => build().sdl(),

    /**
     * Returns the OpenAPI document of the REST routes (`rest` option).
     */
    openapi: () => JSON.parse(build().openapi()),

    /**
     * Stops listening to `pubsub`. Call it before closing its connections.
     */
    close: async () => {
      await engine?.close();
    },
  };
}

export type Rumble = Awaited<ReturnType<typeof rumble>>;
