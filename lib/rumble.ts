import { EnvelopArmorPlugin } from "@escape.tech/graphql-armor";
import type { useSofa } from "@m1212e/sofa-api";
import { trace } from "@opentelemetry/api";
import { merge, once } from "es-toolkit";
import { GraphQLSchema, NoSchemaIntrospectionCustomRule } from "graphql";
import type { ServerOptions } from "graphql-ws";
import {
  Logger,
  createYoga as nativeCreateYoga,
  type Plugin,
  type YogaServerOptions,
} from "graphql-yoga";
import packagejson from "../package.json";
import { createAbilityBuilder } from "./abilityBuilder";
import { createOrderArgImplementer } from "./args/orderArg";
import { createSearchArgImplementer } from "./args/searchArg";
import { createWhereArgImplementer } from "./args/whereArg";
import { clientCreatorImplementer } from "./client/client";
import { type ContextType, createContextFunction } from "./context";
import { createCountQueryImplementer } from "./countQuery";
import { createEnumImplementer, type EnumFieldKeys } from "./enum";
import { errorsLogField } from "./helpers/errorLogging";
import { sofaOpenAPIWebhookDocs } from "./helpers/sofaOpenAPIWebhookDocs";
import {
  ATTR_TRANSPORT,
  errorsAlreadyReported,
  recordSpanErrors,
  telemetryEnabled,
  telemetryLogger,
  traceCorrelationFields,
} from "./helpers/telemetry";
import {
  buildTracedExecute,
  buildTracedSubscribe,
  defaultExecute,
  defaultSubscribe,
} from "./helpers/tracing";
import type { YogaLike } from "./mcp/execute";
import type { RumbleMcpOptions } from "./mcp/server";
import { createObjectImplementer } from "./object";
import { createPubSubInstance } from "./pubsub";
import { createQueryImplementer } from "./query";
import { createSchemaBuilder } from "./schemaBuilder";
import { createSearchColumnRegistry, initSearchIfApplicable } from "./search";
import type { DrizzleInstance } from "./types/drizzleInstanceType";
import { RumbleError } from "./types/rumbleError";
import type {
  CustomRumblePothosConfig,
  RumbleInput,
} from "./types/rumbleInput";

/**
 * Rejects introspection queries. This is all rumble needs from
 * `@graphql-yoga/plugin-disable-introspection`, so it is inlined instead of
 * pulling in that package.
 */
const disableIntrospection: Plugin = {
  onValidate({ addValidationRule }) {
    addValidationRule(NoSchemaIntrospectionCustomRule);
  },
};

/**
 * Mirrors sofa's own default error handler: it derives the HTTP status from
 * `extensions.http` and returns the errors as JSON. rumble only adds telemetry
 * around error handling, so a request that fails must still answer with the
 * status and body a plain sofa setup would have produced.
 */
function sofaErrorResponse(errors: ReadonlyArray<any>): Response {
  let status: number | undefined;
  const headers: Record<string, string> = {
    "Content-Type": "application/json; charset=utf-8",
  };

  for (const error of errors) {
    const http = error?.extensions?.http;
    if (!http) continue;

    if (http.status && (!status || http.status > status)) {
      status = http.status;
    }
    if (http.headers) {
      Object.assign(headers, http.headers);
    }
    // sofa strips this before serializing so the transport hint does not leak
    // into the response body
    delete error.extensions.http;
  }

  return Response.json(
    { errors },
    {
      status: status ?? 500,
      headers,
    },
  );
}

export const rumble = <
  UserContext extends Record<string, any>,
  DB extends DrizzleInstance,
  RequestEvent extends Record<string, any>,
  PothosConfig extends CustomRumblePothosConfig,
  Schema extends Record<string, any>,
  Action extends string = "read" | "update" | "delete",
>(
  rumbleInput: RumbleInput<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  > & {
    schema: Schema;
  },
) => {
  if (!rumbleInput.db._.relations) {
    throw new RumbleError(`
rumble could not find any relations in the provided drizzle instance.
Make sure you import the relations and pass them to the drizzle instance:

export const db = drizzle(
  "postgres://postgres:postgres@localhost:5432/postgres",
  {
    relations, // <--- add this line
  },
);

`);
  }

  if (
    !rumbleInput.schema ||
    typeof rumbleInput.schema !== "object" ||
    Object.keys(rumbleInput.schema).length === 0
  ) {
    throw new RumbleError(`
rumble requires the drizzle schema object to be passed when initializing.
Import your schema module and pass it alongside \`db\`:

import * as schema from "./db/schema";

export const r = rumble({
  db,
  schema, // <--- add this line
});

`);
  }

  // to be able to iterate over the actions, we populate the actions array in case the user does not
  if (!rumbleInput.actions) {
    rumbleInput.actions = ["read", "update", "delete"] as Action[];
  }

  if (rumbleInput.defaultLimit === undefined) {
    rumbleInput.defaultLimit = 100;
  }

  if (rumbleInput.search?.enabled) {
    initSearchIfApplicable(rumbleInput);
  }

  if (rumbleInput.otel?.enabled && !rumbleInput.otel.tracer) {
    rumbleInput.otel.tracer = trace.getTracer(
      "@m1212e/rumble",
      packagejson.version,
    );
  }

  const abilityBuilder = createAbilityBuilder<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >(rumbleInput);

  const context = createContextFunction<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >({
    ...rumbleInput,
    abilityBuilder,
  });

  const { makePubSubInstance, pubsub } = createPubSubInstance<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >({
    ...rumbleInput,
  });

  const { schemaBuilder } = createSchemaBuilder<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >({ ...rumbleInput, pubsub, abilityBuilder });

  const enum_ = createEnumImplementer<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig,
    EnumFieldKeys<Schema>,
    Schema
  >({
    ...rumbleInput,
    schemaBuilder,
  });

  const whereArg = createWhereArgImplementer<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >({
    ...rumbleInput,
    schemaBuilder,
    enumImplementer: enum_,
  });

  const orderArg = createOrderArgImplementer<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >({
    ...rumbleInput,
    schemaBuilder,
  });

  const searchColumns = createSearchColumnRegistry();
  const searchArg = createSearchArgImplementer({
    ...rumbleInput,
    schemaBuilder,
    searchColumns,
  });

  const object = createObjectImplementer<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig,
    Schema
  >({
    ...rumbleInput,
    schemaBuilder,
    makePubSubInstance,
    whereArgImplementer: whereArg,
    orderArgImplementer: orderArg,
    enumImplementer: enum_,
    abilityBuilder,
    searchColumns,
    searchArgImplementer: searchArg,
  });

  const query = createQueryImplementer<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig,
    Schema
  >({
    ...rumbleInput,
    schemaBuilder,
    whereArgImplementer: whereArg,
    orderArgImplementer: orderArg,
    makePubSubInstance,
    searchColumns,
    searchArgImplementer: searchArg,
  });

  const countQuery = createCountQueryImplementer({
    ...rumbleInput,
    schemaBuilder,
    whereArgImplementer: whereArg,
    makePubSubInstance,
  });

  const builtSchema = once(() => {
    let raw: ReturnType<typeof schemaBuilder.toSchema>;
    try {
      raw = schemaBuilder.toSchema();
    } catch (e: any) {
      const msg: string = e?.message ?? String(e);
      const unimplMatch = msg.match(
        /ObjectRef<(.+?)> has not been implemented/,
      );
      if (unimplMatch) {
        throw new RumbleError(
          `Could not build GraphQL schema: the table "${unimplMatch[1]}" is referenced ` +
            `in a relation but has not been registered. Call rumble.object({ table: "${unimplMatch[1]}" }) ` +
            `before building the schema.`,
        );
      }
      throw e;
    }

    const mutation = raw.getMutationType();
    const subscription = raw.getSubscriptionType();
    const emptyMutation =
      mutation && Object.keys(mutation.getFields()).length === 0;
    const emptySubscription =
      subscription && Object.keys(subscription.getFields()).length === 0;

    if (!emptyMutation && !emptySubscription) return raw;

    const config = raw.toConfig();
    const filteredTypes = config.types.filter((t) => {
      if (emptyMutation && t === mutation) return false;
      if (emptySubscription && t === subscription) return false;
      return true;
    });
    return new GraphQLSchema({
      ...config,
      mutation: emptyMutation ? undefined : config.mutation,
      subscription: emptySubscription ? undefined : config.subscription,
      types: filteredTypes,
    });
  });

  /**
   * Wraps the configured rumble logger in the hive `Logger` yoga expects, so
   * yoga's own diagnostics end up in the same structured stream (with the
   * same `rumble.transport` and trace correlation fields) as rumble's entries.
   */
  const yogaLogging = () => {
    const log = telemetryLogger(rumbleInput);
    if (!log) return undefined;

    const emit =
      (level: "debug" | "info" | "warn" | "error") =>
      (...args: unknown[]) => {
        const messages = args.filter(
          (arg): arg is string => typeof arg === "string",
        );
        const rest = args.filter((arg) => typeof arg !== "string");
        const errors = rest.filter((entry) => entry instanceof Error);
        const details = rest.filter((entry) => !(entry instanceof Error));

        log[level](
          {
            [ATTR_TRANSPORT]: "graphql",
            ...traceCorrelationFields(rumbleInput),
            ...(errors.length > 0 ? errorsLogField(errors) : {}),
            ...(details.length > 0 ? { details } : {}),
          },
          messages.join(" ") || "yoga diagnostic",
        );
      };

    return new Logger({
      // let the rumble logger decide what to drop
      level: "debug",
      writers: [
        {
          // the hive logger already turned errors into plain objects here
          write: (level, attrs, msg) =>
            emit(level === "trace" ? "debug" : level)(
              ...(msg ? [msg] : []),
              ...(attrs == null ? [] : [attrs]),
            ),
        },
      ],
    });
  };

  const createYoga = (
    args?:
      | (Omit<YogaServerOptions<RequestEvent, any>, "schema" | "context"> & {
          /**
           * Yoga's `cors` option, except that it defaults to `false` (no CORS headers at all)
           * rather than to Yoga's reflect-any-origin-with-credentials default. Pass the origins
           * that may call the API with their credentials when there are any, e.g.
           * `cors: { origin: ["https://app.example.org"], credentials: true }`.
           */
          cors?: YogaServerOptions<RequestEvent, any>["cors"];
          /**
           * Determines if the API should disclose various things about its structure.
           * Defaults to `process.env.NODE_ENV === "development"`.
           * If enabled, the api will allow introspection requests, provide the graphiql
           * explorer and will not apply the additional envelop armor plugin.
           */
          enableApiDocs?: boolean;
          /**
           * Optional configuration passed to the auto-installed graphql-armor
           * EnvelopArmorPlugin. Only applied when `enableApiDocs` is false
           * (i.e. in production). Useful for relaxing the default depth/alias/
           * directive/token limits when the generated schema legitimately exceeds
           * them. See https://github.com/Escape-Technologies/graphql-armor for available options.
           *
           * @example
           * createYoga({ armorConfig: { maxDepth: { n: 20 } } })
           */
          armorConfig?: Parameters<typeof EnvelopArmorPlugin>[0];
        })
      | undefined,
  ) => {
    const enableApiDocs =
      args?.enableApiDocs ?? process?.env?.NODE_ENV === "development";

    return nativeCreateYoga<RequestEvent>({
      // Yoga's own default reflects any `Origin` with `Access-Control-Allow-Credentials: true`,
      // which lets every website run credentialed queries and mutations against a cookie
      // session. An API that is meant to be reached from other origins has to say which.
      cors: false,
      ...args,
      graphiql: enableApiDocs,
      schema: builtSchema(),
      context,
      // Yoga logs its own diagnostics (unexpected errors, warnings) to the
      // console by default. Routing them into the rumble logger keeps every log
      // line of a request in one structured, trace correlated stream.
      logging: args?.logging ?? yogaLogging() ?? true,
      plugins: [
        ...(args?.plugins ?? []),
        ...(enableApiDocs
          ? []
          : [disableIntrospection, EnvelopArmorPlugin(args?.armorConfig)]),
        telemetryEnabled(rumbleInput)
          ? ({
              // TODO: add trace header per default in http response
              // TODO: Automatic Persisted Queries
              onExecute: ({ setExecuteFn, executeFn }) => {
                setExecuteFn(
                  buildTracedExecute(
                    executeFn,
                    rumbleInput,
                    "graphql",
                  ) as typeof executeFn,
                );
              },
              onSubscribe: ({ setSubscribeFn, subscribeFn }) => {
                setSubscribeFn(
                  buildTracedSubscribe(
                    subscribeFn,
                    rumbleInput,
                    "graphql",
                  ) as typeof subscribeFn,
                );
              },
            } as Plugin)
          : false,
      ].filter(Boolean),
    });
  };

  const createSofa = async (
    args: Omit<Parameters<typeof useSofa>[0], "schema" | "context">,
  ) => {
    const { useSofa: useSofaFn } = await import("@m1212e/sofa-api");
    if (args.openAPI) {
      merge(args.openAPI, sofaOpenAPIWebhookDocs);
    }

    const userErrorHandler = args.errorHandler;

    return useSofaFn({
      ...args,
      schema: builtSchema(),
      context,
      execute: buildTracedExecute(
        args.execute ?? defaultExecute,
        rumbleInput,
        "rest",
      ) as any,
      subscribe: buildTracedSubscribe(
        args.subscribe ?? defaultSubscribe,
        rumbleInput,
        "rest",
      ) as any,
      errorHandler(errors) {
        if (!errorsAlreadyReported(errors)) {
          recordSpanErrors(trace.getActiveSpan(), errors);

          const log = telemetryLogger(rumbleInput);
          log?.error(
            {
              [ATTR_TRANSPORT]: "rest",
              ...traceCorrelationFields(rumbleInput),
              ...errorsLogField(errors),
            },
            "rest request failed",
          );
        }

        return (userErrorHandler?.(errors) ??
          sofaErrorResponse(errors)) as ReturnType<
          NonNullable<typeof userErrorHandler>
        >;
      },
    });
  };

  const createWs = <
    Options extends ServerOptions<any, any>,
    Rest extends unknown[],
    Return,
  >(
    implementation: (options: Options, ...rest: Rest) => Return,
    args: Omit<Options, "schema" | "context">,
    ...rest: Rest
  ): Return => {
    return implementation(
      {
        ...args,
        schema: builtSchema(),
        context,
        execute: buildTracedExecute(
          (args as any).execute ?? defaultExecute,
          rumbleInput,
          "ws",
        ) as any,
        subscribe: buildTracedSubscribe(
          (args as any).subscribe ?? defaultSubscribe,
          rumbleInput,
          "ws",
        ) as any,
      } as Options,
      ...rest,
    );
  };

  const createMcp = async <Principal>(
    args: Omit<RumbleMcpOptions<Principal, RequestEvent>, "yoga"> & {
      /**
       * The yoga instance the tools run operations through. Defaults to a new
       * `createYoga()`; pass your own when it carries plugins (error masking,
       * locale) the assistant's operations should go through as well.
       */
      yoga?: YogaLike<RequestEvent>;
    },
  ) => {
    if (!rumbleInput.mcp?.enabled) {
      throw new RumbleError(
        "createMcp is experimental and off by default. Enable it with `mcp: { enabled: true }` when initializing rumble.",
      );
    }
    const { createRumbleMcp } = await import("./mcp/server");
    return createRumbleMcp<Principal, RequestEvent>({
      ...args,
      yoga: args.yoga ?? createYoga(),
    });
  };

  const clientCreator = clientCreatorImplementer<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >({
    ...rumbleInput,
    builtSchema,
  });

  return {
    /**
       * The ability builder. Use it to declare whats allowed for each entity in your DB.
       *
       * @example
       *
       * ```ts
       * // users can edit themselves
       abilityBuilder.users
         .allow(["read", "update", "delete"])
         .when(({ userId }) => ({ where: eq(schema.users.id, userId) }));

       // everyone can read posts
       abilityBuilder.posts.allow("read");
       *
       * ```
       */
    abilityBuilder,
    /**
     * The pothos schema builder. See https://pothos-graphql.dev/docs/plugins/drizzle
     */
    schemaBuilder,
    /**
     * Creates the native yoga instance. Can be used to run an actual HTTP server.
     *
     * @example
     *
     * ```ts
     * import { createServer } from "node:http";
     * const server = createServer(createYoga());
     * server.listen(3000, () => {
     *   console.info("Visit http://localhost:3000/graphql");
     * });
     * ```
     * https://the-guild.dev/graphql/yoga-server/docs#server
     */
    createYoga,
    /**
     * Creates a sofa instance to offer a REST API.
     *
     * ```ts
     * import express from "express";
     *
     * const app = express();
     * const sofa = createSofa(...);
     *
     * app.use("/api", useSofa({ schema }));
     * ```
     * https://the-guild.dev/graphql/sofa-api/docs#usage
     */
    createSofa,
    /**
     * Creates a WebSocket server handler for GraphQL subscriptions.
     * Pass the ws implementation function as the first argument and rumble will
     * inject the schema and context automatically.
     *
     * @example
     *
     * ```ts
     * // ws
     * import { useServer } from "graphql-ws/use/ws";
     * import { WebSocketServer } from "ws";
     * const wss = new WebSocketServer({ port: 4000 });
     * const disposable = createWs(useServer, { ... }, wss);
     *
     * // bun
     * import { makeHandler } from "graphql-ws/use/bun";
     * Bun.serve({ websocket: createWs(makeHandler, { ... }), ... });
     * ```
     */
    createWs,
    /**
     * Experimental, behind `mcp: { enabled: true }`: creates an MCP server for
     * AI assistants. They act with the rights of whoever connects them (OAuth),
     * run read-only queries, call only mutations opted in with `mcpTool(...)`,
     * and see personal data redacted per the data policy. See
     * `@m1212e/rumble/mcp` for the helpers and the README for a walkthrough.
     *
     * @example
     *
     * ```ts
     * const mcp = await r.createMcp({
     *   name: "my-app",
     *   version: "1.0.0",
     *   instructions: "What the app is and how to work with it.",
     *   auth: {
     *     resource: "https://app.example.org/mcp",
     *     resourceName: "My App",
     *     discoveryUrl: "https://auth.example.org/.well-known/openid-configuration",
     *     principalOf: ({ sub }) => ({ userId: sub }),
     *   },
     *   graphqlContext: ({ request, principal }) => ({ request, principal }), // your RequestEvent
     *   whoami: async (principal) => principal,
     *   reportError: (message, error) => console.error(message, error),
     * });
     * // routes: `mcp.handle(request)` on the endpoint, `mcp.preflight()` for
     * // OPTIONS, and the two well-known metadata documents
     * // (`protectedResourceMetadata`, `authorizationServerMetadata`)
     * ```
     */
    createMcp,
    /**
     * A function for creating default objects for your schema
     */
    object,
    /**
     * A function for creating where args to filter entities
     */
    whereArg,
    /**
     * A function for creating order args to sort entities
     */
    orderArg,
    /**
     * A function for creating default READ queries.
     * Make sure the objects for the table you are creating the queries for are implemented
     */
    query,
    /**
     * A function for creating a pubsub instance for a table. Use this to publish or subscribe events
     */
    pubsub: makePubSubInstance,
    /**
     * A function to implement enums for graphql usage.
     * The other helpers use this helper internally so in most cases you do not have to
     * call this helper directly, unless you need the reference to an enum type
     */
    enum_,
    /**
     * Create a client to consume a rumble graphql api at the specified location.
     * Requires GraphQL, does not work with the SOFA REST API.
     */
    clientCreator,
    /**
     * A function for creating count queries for your tables
     */
    countQuery,
    /**
     * The generated GraphQL schema. You can use this for example to create a GraphQL server with a different library than Yoga or to generate types with codegen.
     * When calling this function, the schema will be built for the first time and cached for later usage. So you can call this function multiple times without performance issues.
     * After calling, you cannot adjust the schema via the schema builder
     */
    buildSchema: builtSchema,
    /**
     * The context your resolvers receive, abilities included. Use it to type
     * helpers that take the context or its abilities. Only meant for
     * `typeof`, the value is undefined at runtime.
     *
     * @example
     *
     * ```ts
     * const r = rumble({ db, schema, context });
     * type Context = typeof r.$inferContext;
     *
     * async function ownPosts(ctx: Context) {
     *   return db.query.posts.findMany(
     *     (await ctx.abilities.posts.filter("read")).query.many,
     *   );
     * }
     * ```
     */
    $inferContext: undefined as unknown as ContextType<
      UserContext,
      DB,
      RequestEvent,
      Action,
      PothosConfig
    >,
  };
};
