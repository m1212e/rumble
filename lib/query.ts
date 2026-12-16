import { sql } from "drizzle-orm";
import pluralize from "pluralize";
import { guardFilterInput } from "./abilityBuilder";
import type { OrderArgImplementerType } from "./args/orderArg";
import type { SearchArgImplementerType } from "./args/searchArg";
import type { WhereArgImplementerType } from "./args/whereArg";
import { assertFindFirstExists } from "./helpers/asserts";
import { isPostgresDB } from "./helpers/determineDialectFromSchema";
import { mapNullFieldsToUndefined } from "./helpers/mapNullFieldsToUndefined";
import { deepSetProto } from "./helpers/protoMapper";
import { tableHelper } from "./helpers/tableHelpers";
import {
  type TelemetryConfig,
  traceCorrelationFields,
} from "./helpers/telemetry";
import type { MakePubSubInstanceType } from "./pubsub";
import { adjustQueryArgsForSearch, type SearchColumnRegistry } from "./search";
import type {
  DrizzleInstance,
  DrizzleQueryFunction,
  TableRelationNames,
} from "./types/drizzleInstanceType";
import { RumbleError } from "./types/rumbleError";
import type {
  CustomRumblePothosConfig,
  RumbleInput,
} from "./types/rumbleInput";
import type { SchemaBuilderType } from "./types/schemaBuilderType";

export const createQueryImplementer = <
  UserContext extends Record<string, any>,
  DB extends DrizzleInstance,
  RequestEvent extends Record<string, any>,
  Action extends string,
  PothosConfig extends CustomRumblePothosConfig,
  Schema extends Record<string, any>,
>({
  db,
  schemaBuilder,
  search,
  otel,
  logger: loggerConfig,
  whereArgImplementer,
  orderArgImplementer,
  makePubSubInstance,
  searchColumns,
  searchArgImplementer,
}: RumbleInput<UserContext, DB, RequestEvent, Action, PothosConfig, Schema> & {
  searchColumns: SearchColumnRegistry;
  searchArgImplementer: SearchArgImplementerType<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >;
  schemaBuilder: SchemaBuilderType<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >;
  whereArgImplementer: WhereArgImplementerType<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >;
  orderArgImplementer: OrderArgImplementerType<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >;
  makePubSubInstance: MakePubSubInstanceType<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >;
}) => {
  const registeredQueryFieldNames = new Set<string>();
  const telemetryConfig: TelemetryConfig = { otel, logger: loggerConfig };

  return <TableName extends TableRelationNames<DB>>({
    table,
    readAction = "read" as Action,
    listAction = "read" as Action,
    findFirst,
    findMany,
  }: {
    /**
     * The table for which to implement the query
     */
    table: TableName;
    /**
     * Which action should be used for reading single entities
     * @default "read"
     */
    readAction?: Action;
    /**
     * Which action should be used for listing many entities
     * @default "read"
     */
    listAction?: Action;

    // The handlers return rows, or a drizzle query (a thenable) that resolves to them. Not
    // typed as `ReturnType` of drizzle's own findMany/findFirst: since drizzle 1.0.0-rc.5
    // that is a driver-kinded type `ReturnType` cannot resolve, and it came out as `any`.
    findMany?: (p: {
      tx: DB | Parameters<Parameters<DB["transaction"]>[0]>[0];
      filter: Parameters<DrizzleQueryFunction<DB>[TableName]["findMany"]>[0];
      queryArgs: Parameters<DrizzleQueryFunction<DB>[TableName]["findMany"]>[0];
    }) => PromiseLike<Record<string, unknown>[]>;

    findFirst?: (p: {
      tx: DB;
      filter: Parameters<DrizzleQueryFunction<DB>[TableName]["findFirst"]>[0];
      queryArgs: Parameters<
        DrizzleQueryFunction<DB>[TableName]["findFirst"]
      >[0];
    }) => PromiseLike<Record<string, unknown> | undefined>;
  }) => {
    const WhereArg = whereArgImplementer({
      table: table,
    });
    const OrderArg = orderArgImplementer({
      table: table,
    });
    const tableSchema = tableHelper({
      db,
      table,
    });
    const primaryKeyName = Object.keys(tableSchema.primaryKey)[0]!;

    const { registerOnInstance } = makePubSubInstance({ table: table });

    const pluralName = pluralize.plural(String(table));
    const singularName = pluralize.singular(String(table));
    for (const name of [pluralName, singularName]) {
      if (registeredQueryFieldNames.has(name)) {
        throw new RumbleError(
          `Duplicate query field "${name}": the table "${String(table)}" generates a ` +
            `query field that collides with one already registered. Use unique table names ` +
            `(or refNames) to avoid plural/singular collisions (e.g. "post" and "posts").`,
        );
      }
      registeredQueryFieldNames.add(name);
    }

    return schemaBuilder.queryFields((t) => {
      // read here, while the schema is built, so the order objects and queries
      // are registered in does not matter
      const SearchArg = searchArgImplementer({ dbName: tableSchema.dbName });

      const manyArgs = {
        where: t.arg({ type: WhereArg, required: false }),
        orderBy: t.arg({ type: OrderArg, required: false }),
        limit: t.arg.int({ required: false }),
        offset: t.arg.int({ required: false }),
        ...(SearchArg
          ? { search: t.arg({ type: SearchArg, required: false }) }
          : {}),
      };

      return {
        [pluralName]: t.drizzleField({
          type: [table],
          nullable: false,
          smartSubscription: true,
          maskColumnsAction: listAction,
          description: `List all ${pluralName}`,
          subscribe: (subscriptions, _root, _args, _ctx, _info) => {
            registerOnInstance({
              instance: subscriptions,
              action: "created",
            });
            registerOnInstance({
              instance: subscriptions,
              action: "removed",
            });
          },
          args: manyArgs,
          resolve: async (query, _root, executorArgs, ctx, _info) => {
            // The executor memoizes arguments, so every re-run of a live query
            // gets the args object of its first run. Everything below writes to
            // args (guarded where/orderBy, search), so work on a copy: written
            // back, the guarded where would be guarded again on every change.
            const args = { ...executorArgs };

            // args does not have Object.prototype as prototype, so we need to set it
            // otherwise some libraries (like drizzle-orm) might have issues with it
            deepSetProto(args);

            // the client may only filter and sort by what it may read
            const guarded = await guardFilterInput(
              ctx.abilities,
              String(table),
              listAction,
              { where: args.where, orderBy: args.orderBy },
            );
            if (args.where) (args as any).where = guarded.where;
            if (args.orderBy) (args as any).orderBy = guarded.orderBy;

            adjustQueryArgsForSearch({
              search,
              searchColumns,
              args,
              tableSchema,
              abilities: await ctx.abilities[table].filter(listAction),
            });

            const mappedArgs = mapNullFieldsToUndefined(args);
            const filter = (
              await ctx.abilities[table].filter(listAction)
            ).merge(mappedArgs as any).query.many;

            if (mappedArgs.offset) {
              (filter as any).offset = mappedArgs.offset;
            }

            if (mappedArgs.orderBy) {
              (filter as any).orderBy = mappedArgs.orderBy;
            }

            const queryArgs = query(filter as any);

            if ((filter as any).columns) {
              queryArgs.columns = (filter as any).columns;
            }

            const run = findMany
              ? (tx: DB) => findMany({ tx, filter: filter as any, queryArgs })
              : (tx: any) => (tx.query as any)[table].findMany(queryArgs);

            // adjustQueryArgsForSearch left only the term in `search`
            const searchTerm: unknown = (args as { search?: unknown }).search;
            if (
              search?.enabled &&
              typeof searchTerm === "string" &&
              searchTerm.length > 0 &&
              search?.cpu_operator_cost
            ) {
              return db.transaction(async (tx: any) => {
                if (isPostgresDB(tx)) {
                  await tx.execute(
                    sql.raw(
                      `SET cpu_operator_cost = ${search.cpu_operator_cost};`,
                    ),
                  );
                } else {
                  const msg =
                    "Database dialect is not postgresql, cannot set cpu_operator_cost.";
                  const log = loggerConfig?.enabled
                    ? loggerConfig.logger
                    : undefined;
                  log
                    ? log.info(traceCorrelationFields(telemetryConfig), msg)
                    : console.info(msg);
                }

                return run(tx);
              });
            }

            return run(db);
          },
        }),
        [singularName]: t.drizzleField({
          type: table,
          nullable: false,
          smartSubscription: true,
          maskColumnsAction: readAction,
          description: `Get a single ${singularName} by ID`,
          args: {
            id: t.arg.id({ required: true }),
          },
          resolve: async (query, _root, args, ctx, _info) => {
            deepSetProto(args);

            const filter = (
              await (ctx.abilities as any)[table].filter(readAction)
            ).merge({ where: { [primaryKeyName]: args.id } }).query.single;
            const queryArgs = query(filter);

            if (filter.columns) {
              queryArgs.columns = filter.columns;
            }

            return findFirst
              ? findFirst({ tx: db, filter: filter as any, queryArgs })
              : (db.query as any)[table]
                  .findFirst(queryArgs)
                  .then(assertFindFirstExists);
          },
        }),
      };
    });
  };
};
