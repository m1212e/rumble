// rumble on the shared Rust engine. This file maps the TypeScript API onto
// the engine; queries, abilities and the GraphQL schema all live in Rust.

import { type Engine, EngineBuilder, type Session } from "#wasm";
import { createAbilityBuilder } from "./abilities";
import { catalogFromDrizzle } from "./catalog";
import type { generateFromSchema } from "./client/generate/generate";
import { customTypes } from "./customTypes";
import { toDriver } from "./driver";
import { RumbleError } from "./error";
import { createFields } from "./filters";
import { configure, type RumbleOptions } from "./options";
import { createRequestTools } from "./tools";
import { createTransport } from "./transport";
import type {
  ArgsOf,
  FieldConfig,
  FieldsOf,
  ObjectRef,
  RowOf,
  SubscriptionFieldConfig,
  TableKeys,
} from "./types";

export type {
  Cors,
  Limits,
  McpConfig,
  Options,
  RestConfig,
  Search,
  Toggle,
} from "#wasm";
export type { AbilityBuilder } from "./abilities";
export { type Driver, pgDriver } from "./driver";
export { RumbleError, type RumbleErrorCode } from "./error";
export { and, Filter, not, or } from "./filters";
export type {
  ErrorInfo,
  McpCall,
  RumbleOptions,
  WebhookOptions,
} from "./options";
export { type PubSub, postgresPubSub, redisPubSub } from "./pubsub";
export {
  type AddressShape,
  type NormalizedAddress,
  normalizeEmailAddress,
  normalizePersonName,
  normalizePhoneNumber,
  parseAddressInput,
} from "./scalars";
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

const DEFAULT_ACTIONS = ["read", "create", "update", "delete"] as const;

type ClientOptions = Parameters<typeof generateFromSchema>[0];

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
  const { catalog, columns } = catalogFromDrizzle(relations);
  const builder: EngineBuilder = await EngineBuilder.create(
    JSON.stringify(catalog),
    toDriver(options.db),
  );
  const { onError, instance } = await configure(builder, options);
  const pubsub = options.pubsub;

  let engine: Engine | undefined;
  const pathFn = (model: string, segments: string[]) =>
    engine ? engine.path(model, segments) : builder.path(model, segments);
  const fields = createFields(catalog, pathFn);

  const ensureNotBuilt = (what: string) => {
    if (engine)
      throw new RumbleError(
        `rumble: ${what} must be called before the first request`,
      );
  };

  const abilityBuilder = createAbilityBuilder<DB, Ctx, Action>(
    builder,
    columns,
    fields,
    ensureNotBuilt,
  );
  const requestTools = createRequestTools<DB, Action>(
    options.db,
    relations,
    fields,
  );

  // the engine resolvers call: (parent, args, ctx, session)
  const resolver =
    (config: FieldConfig<any, any, any, Ctx, DB, Action>) =>
    async (parent: unknown, args: any, ctx: Ctx, session: Session) =>
      config.resolve(parent, args, ctx, requestTools(session));

  const fieldDef = (
    name: string,
    config: FieldConfig<any, any, any, Ctx, DB, Action>,
  ) => {
    const type = config.type as unknown;
    const base = {
      name,
      description: config.description,
      args: Object.entries(config.args ?? {}),
      mcp: config.mcp,
      resolve: resolver(config),
    };
    if (typeof type === "string") return { ...base, type };
    const list = Array.isArray(type);
    const ref = (list ? (type as unknown[])[0] : type) as ObjectRef<any>;
    if (!ref || typeof ref !== "object" || !("table" in ref)) {
      throw new RumbleError(`rumble: field "${name}" has an invalid type`);
    }
    return { ...base, model: ref.table, list, nullable: !!config.nullable };
  };

  /** Implements the GraphQL object type of `table`, named like the table (`posts` is `Post`) unless `refName` says otherwise. */
  function implementObject<T extends Tables>(config: {
    table: T;
    refName?: string;
    fields?: Record<
      string,
      FieldConfig<RowOf<DB, T>, any, any, Ctx, DB, Action>
    >;
    /** The columns `search` looks at: all text columns without, `false` for no search. */
    search?: false | { columns: readonly (keyof RowOf<DB, T> & string)[] };
  }): ObjectRef<T> {
    ensureNotBuilt("object()");
    const name = config.refName ?? defaultTypeName(config.table);
    builder.object(
      config.table,
      name,
      Object.entries(config.fields ?? {}).map(([n, f]) => fieldDef(n, f)),
      config.search === false
        ? null
        : config.search
          ? [...config.search.columns]
          : undefined,
    );
    return { table: config.table, name };
  }

  /** Implements the list and single queries (and their subscription twins) of `table`: `posts(where, orderBy, limit, offset, search)` and `post(id)`. */
  function implementQuery<T extends Tables>(config: {
    table: T;
    listName?: string;
    singleName?: string;
    /** The action the list query checks (default `read`). */
    listAction?: Action;
    /** The action the single query checks (default `read`). */
    readAction?: Action;
  }) {
    ensureNotBuilt("query()");
    builder.query(
      config.table,
      config.listName,
      config.singleName,
      config.listAction,
      config.readAction,
    );
  }

  /** Implements the count query of `table`: `postsCount(where)`. */
  function implementCount<T extends Tables>(config: {
    table: T;
    name?: string;
    isAllowed?: (ctx: Ctx) => boolean | Promise<boolean>;
    listAction?: Action;
  }) {
    ensureNotBuilt("countQuery()");
    builder.count(
      config.table,
      config.name,
      config.isAllowed,
      config.listAction,
    );
  }

  function queryField<const A extends Record<string, string>>(
    name: string,
    config: FieldConfig<null, A, any, Ctx, DB, Action>,
  ) {
    ensureNotBuilt("queryField()");
    builder.queryField(fieldDef(name, config));
  }

  /** A subscription field with its own events, e.g. from an async generator. */
  function subscriptionField<const A extends Record<string, string>>(
    name: string,
    config: SubscriptionFieldConfig<A, Ctx, DB, Action>,
  ) {
    ensureNotBuilt("subscriptionField()");
    builder.subscriptionField({
      ...fieldDef(
        name,
        config as unknown as FieldConfig<any, any, any, Ctx, DB, Action>,
      ),
      subscribe: (
        args: ArgsOf<A>,
        ctx: Ctx,
        session: Session,
        signal: AbortSignal,
      ) => config.subscribe(args, ctx, requestTools(session), signal),
    });
  }

  function mutationField<const A extends Record<string, string>>(
    name: string,
    config: FieldConfig<null, A, any, Ctx, DB, Action>,
  ) {
    ensureNotBuilt("mutationField()");
    builder.mutationField(fieldDef(name, config));
  }

  let unsubscribe: Promise<unknown> | undefined;
  const build = () => {
    if (engine) return engine;
    const e = builder.build();
    engine = e;
    if (pubsub) {
      unsubscribe = Promise.resolve(
        pubsub.subscribe((message) => {
          const i = message.indexOf(":");
          // this instance's own changes were delivered already
          if (i > 0 && message.slice(0, i) !== instance)
            e.notify(message.slice(i + 1));
        }),
      ).catch((err) => {
        onError(`pubsub subscribe failed: ${err}`);
        return undefined;
      });
    }
    return e;
  };

  const { execute, handle, subscribe, websocket, handleWebSocket } =
    createTransport<Ctx, Event>(build, options.context);

  /**
   * Writes a typed client (urql, graphcache, subscriptions) for this API to
   * `outputPath`: `client.ts` and `schema.ts`. Run it in development, e.g.
   * on server start; it only rewrites files whose content changed.
   */
  async function clientCreator(
    config: Omit<ClientOptions, "schema" | "rumbleImportPath"> & {
      /** Where the generated code imports the client runtime from. */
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
    abilityBuilder,
    /** Filter builders per table, e.g. `fields.users.email.eq(x)`. */
    fields: new Proxy({} as any, { get: (_, t: string) => fields.of(t) }) as {
      [T in Tables]: FieldsOf<DB, T>;
    },
    implementObject,
    implementQuery,
    implementCount,
    queryField,
    mutationField,
    subscriptionField,
    ...customTypes(builder, ensureNotBuilt),
    build: () => {
      build();
    },
    execute,
    handle,
    clientCreator,
    subscribe,
    websocket,
    handleWebSocket,
    /**
     * Announces that rows of `table` changed outside rumble (raw SQL, another
     * service), so every subscription reading it runs again. rumble's own
     * writes announce themselves, with their rows. When you know the rows,
     * `updated`, `inserted` and `deleted` re-run only what they concern.
     */
    changed: (table: Tables) => build().changed(table),
    /**
     * Announces updates of these rows (primary keys; arrays for composite
     * keys): subscriptions holding one of them run again, and list queries
     * they may now enter. Shared with other instances through `pubsub`.
     */
    updated: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "update", ids),
    /**
     * Subscriptions running now (query subscriptions and subscription fields, on
     * every transport): watch it to spot clients that never stop.
     */
    activeSubscriptions: () => build().activeSubscriptions(),
    /**
     * Groups of query subscriptions sharing one run per change: equal queries and
     * variables whose callers resolved the same abilities.
     */
    sharedSubscriptionGroups: () => build().sharedSubscriptionGroups(),
    /** Announces new rows: subscriptions they may enter run again. */
    inserted: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "insert", ids),
    /** Announces deleted rows: subscriptions holding one of them run again. */
    deleted: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "delete", ids),
    /** The schema in SDL. */
    sdl: () => build().sdl(),
    /** An OpenAPI 3 description of the REST routes (see the `rest` option). */
    openapi: () => JSON.parse(build().openapi()),
    /** Stops listening to the `pubsub`, e.g. before closing its connections. */
    close: async () => {
      const stop = await unsubscribe;
      if (typeof stop === "function") stop();
    },
  };
}

function defaultTypeName(table: string) {
  const singular = table.endsWith("ies")
    ? `${table.slice(0, -3)}y`
    : table.endsWith("s")
      ? table.slice(0, -1)
      : table;
  return singular.charAt(0).toUpperCase() + singular.slice(1);
}

export type Rumble = Awaited<ReturnType<typeof rumble>>;
