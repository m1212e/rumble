import type { FieldMap } from "@pothos/core";
import type { DrizzleObjectFieldBuilder } from "@pothos/plugin-drizzle";
import { is, One } from "drizzle-orm";
import { PgColumn } from "drizzle-orm/pg-core";
import { capitalize } from "es-toolkit";
import pluralize from "pluralize";
import {
  type AbilityBuilderType,
  guardFilterInput,
  relationColumnKeys,
  relationExposure,
} from "./abilityBuilder";
import type { OrderArgImplementerType } from "./args/orderArg";
import type { SearchArgImplementerType } from "./args/searchArg";
import type { WhereArgImplementerType } from "./args/whereArg";
import { type EnumImplementerType, isEnumSchema } from "./enum";
import { buildPothosResponseTypeFromGraphQLType } from "./helpers/sqlTypes/mapDrizzleTypeToGraphQlType";
import type { PossibleSQLType } from "./helpers/sqlTypes/types";
import { tableHelper } from "./helpers/tableHelpers";
import {
  ATTR_TABLE,
  type TelemetryConfig,
  traceCorrelationFields,
} from "./helpers/telemetry";
import type { MakePubSubInstanceType } from "./pubsub";
import {
  adjustQueryArgsForSearch,
  type ObjectSearchConfig,
  type SearchColumnRegistry,
} from "./search";
import type {
  DrizzleInstance,
  DrizzleTableValueType,
  TableRelationNames,
} from "./types/drizzleInstanceType";
import { RumbleError } from "./types/rumbleError";
import type {
  CustomRumblePothosConfig,
  RumbleInput,
} from "./types/rumbleInput";
import type { SchemaBuilderType } from "./types/schemaBuilderType";

// TODO remove as many as any types as possible here

//TODO this is a bit flaky, we should check if we can determine the config object more reliably
//TODO maybe a plugin can place some marker field on these objects?
// like this?
// if (t instanceof DrizzleObjectOptions) {
//   return true;
// }

const isProbablyAConfigObject = (t: any) => {
  if (typeof t !== "object") {
    return false;
  }

  if (
    Object.keys(t).some((k) =>
      [
        "args",
        "nullable",
        "query",
        "subscribe",
        "description",
        "type",
        "resolve",
      ].find((e) => e === k),
    )
  )
    return true;
  return false;
};

export const createObjectImplementer = <
  UserContext extends Record<string, any>,
  DB extends DrizzleInstance,
  RequestEvent extends Record<string, any>,
  Action extends string,
  PothosConfig extends CustomRumblePothosConfig,
  Schema extends Record<string, any>,
>({
  db,
  search,
  otel,
  logger: loggerConfig,
  schemaBuilder,
  makePubSubInstance,
  whereArgImplementer,
  orderArgImplementer,
  enumImplementer,
  abilityBuilder,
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
  enumImplementer: EnumImplementerType<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig,
    any
  >;
  makePubSubInstance: MakePubSubInstanceType<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >;
  abilityBuilder: AbilityBuilderType<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >;
}) => {
  type SchemaBuilder = SchemaBuilderType<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >;
  const telemetryConfig: TelemetryConfig = { otel, logger: loggerConfig };
  /**
   * Schema construction warnings go through the configured logger when there is
   * one, so they end up in the same structured stream as everything else, and
   * fall back to the console otherwise.
   */
  const warn = (msg: string, fields: Record<string, unknown> = {}) => {
    const log = loggerConfig?.enabled ? loggerConfig.logger : undefined;
    if (log) {
      log.warn({ ...fields, ...traceCorrelationFields(telemetryConfig) }, msg);
    } else {
      console.warn(msg);
    }
  };
  return <TableName extends TableRelationNames<DB>, RefName extends string>({
    table,
    refName,
    readAction = "read" as Action,
    search: searchConfig,
    adjust,
  }: {
    /**
     * The table you want to be used as reference for the object creation.
     */
    table: TableName;
    /**
     * The name you want this object to have in your graphql schema.
     * Rumble will create a reasonable default if not specified.
     */
    refName?: RefName;
    /**
     * The action used for read access to the table.
     * Defaults to "read".
     */
    readAction?: Action;
    /**
     * Which columns a search of this table looks at, in its list query and in
     * every relation field leading to it. `false` removes the `search`
     * argument for the table. Without it every text and id column is searched.
     * Either way only the columns the caller may read on every row are.
     */
    search?: ObjectSearchConfig<
      Extract<keyof DrizzleTableValueType<DB, TableName>, string>
    >;
    /**
     * A function which can be used to adjust the fields of the object.
     * You can extend the object by specifying fields that do not exist as
     * per your db schema, or overwrite existing fields with the same name.
     * In case you do overwrite, rumble will set proper nullability and
     * subscription properties if you do not specify them explicitly.
     */
    adjust?:
      | ((
          t: DrizzleObjectFieldBuilder<
            SchemaBuilder["$inferSchemaTypes"],
            SchemaBuilder["$inferSchemaTypes"]["DrizzleRelations"][TableName],
            DrizzleTableValueType<DB, TableName>
          >,
        ) => FieldMap)
      | undefined;
  }) => {
    const tableSchema = tableHelper({ db, table });
    abilityBuilder._.registerReadAction(table, readAction);
    if (searchConfig !== undefined) {
      searchColumns.register({ tableSchema, config: searchConfig });
    }

    if (Object.keys(tableSchema.primaryKey).length === 0) {
      warn(
        `Could not find primary key for ${String(table)}. Cannot register subscriptions!`,
        { [ATTR_TABLE]: String(table) },
      );
    }
    // rows are keyed by ts names, not database names
    const primaryKeyName = Object.keys(tableSchema.primaryKey)[0];

    const { registerOnInstance } = makePubSubInstance({ table: table });

    return schemaBuilder.drizzleObject(table, {
      name: refName ?? capitalize(String(table)),
      subscribe: (subscriptions, element, _context) => {
        if (!primaryKeyName) return;
        const primaryKeyValue = (element as any)[primaryKeyName];
        if (!primaryKeyValue) {
          warn(
            `Could not find primary key value for element on ${String(table)}. Cannot register subscription!`,
            { [ATTR_TABLE]: String(table) },
          );
          return;
        }

        //TODO maybe register non specific update calls aswell?
        registerOnInstance({
          instance: subscriptions,
          action: "updated",
          primaryKeyValue: primaryKeyValue,
        });
      },
      applyFilters: abilityBuilder?._.registeredFilters({
        table,
        action: readAction,
      }),
      maskColumns: ({ context, entities, action }) =>
        abilityBuilder._.maskColumns({
          table,
          action: (action as Action | undefined) ?? readAction,
          abilities: (context as any).abilities,
          entities,
        }),
      maskPrimaryKeys: {
        fields: Object.keys(tableSchema.primaryKey),
        isHidden: (context, row) =>
          abilityBuilder._.primaryKeyHidden((context as any).abilities, row),
      },
      maskRelations: {
        fields: Object.fromEntries(
          Object.entries(tableSchema.relations ?? {}).map(([key, relation]) => [
            key,
            {
              many: !is(relation, One),
              sourceColumns: relationColumnKeys(
                db,
                tableSchema.tsName,
                (relation as any).sourceColumns,
              ),
            },
          ]),
        ),
        isHidden: (context, row, columns) =>
          abilityBuilder._.columnsHidden(
            (context as any).abilities,
            row,
            columns,
            Object.keys(tableSchema.primaryKey),
          ),
      },
      fields: (t) => {
        const columns = tableSchema.columns;

        // in case the user makes adjustments we want to store away which
        // pothos function was called with what config
        // this is mapped to the ref which later can be used to
        // reference these parameters while iterating over the fields
        // and checking against the userAdjustments object
        // this is necessary to e.g. merge nullability info from the database schema
        // or register subscriptions on relations
        const configMap = new Map<
          any,
          {
            creatorFunction: (...p: any[]) => any;
            params: any[];
            configObject: any;
          }
        >();
        // stores the results of the user adjustments
        // also stores all the used pothos functions and the configs
        // provided by the user so we can extend that if necessary
        const userAdjustments =
          adjust?.(
            new Proxy(t, {
              get: (target, prop, _receiver) => {
                if (
                  // we only care for field/relation functions
                  typeof (target as any)[prop] !== "function" ||
                  prop === "arg" ||
                  prop === "builder" ||
                  prop === "graphqlKind" ||
                  prop === "kind" ||
                  prop === "listRef" ||
                  prop === "table" ||
                  prop === "typename" ||
                  prop === "variant" ||
                  prop.toString().startsWith("boolean") ||
                  prop.toString().startsWith("float") ||
                  prop.toString().startsWith("id") ||
                  prop.toString().startsWith("int") ||
                  prop.toString().startsWith("string") ||
                  prop.toString().startsWith("expose")
                ) {
                  return (target as any)[prop];
                }

                return (...params: any[]) => {
                  const ref = (target as any)[prop](...params);
                  const configObject = params.find(isProbablyAConfigObject);
                  if (!configObject)
                    throw new RumbleError(
                      "Expected config object to be passed to adjust field",
                    );

                  configMap.set(ref, {
                    params,
                    creatorFunction: (target as any)[prop],
                    configObject,
                  });
                  return ref;
                };
              },
            }) as any,
          ) ?? {};

        const fields = Object.entries(columns).reduce(
          (acc, [key, column]) => {
            // GraphQL reserves all names beginning with "__" for introspection.
            // Skip such columns silently — the user must expose them manually
            // via `adjust` if they truly need them.
            if (key.startsWith("__")) {
              warn(
                `Skipping column "${key}" on table "${tableSchema.tsName}": names starting with "__" are reserved by GraphQL introspection. Use a custom adjust() call if you really need to expose this column.`,
                { [ATTR_TABLE]: tableSchema.tsName },
              );
              return acc;
            }

            // in case the user wants to overwrite a field
            // we want to merge with our stuff in case the user
            // did not specify it themselves
            if (userAdjustments[key]) {
              const { params, creatorFunction, configObject } = configMap.get(
                userAdjustments[key],
              )!;

              if (typeof configObject.nullable !== "boolean") {
                configObject.nullable = !column.notNull;
              }

              userAdjustments[key] = creatorFunction.bind(t)(...params);
              return acc;
            }

            // Array columns only exist on Postgres; `dimensions` is a runtime
            // property of PgColumn instances. Gate via is() so MySQL/SQLite
            // columns aren't probed for a field they don't have.
            let isArray = false;
            if (is(column, PgColumn)) {
              const dimensions = (column as PgColumn & { dimensions?: number })
                .dimensions;
              if (dimensions && dimensions > 0) {
                if (dimensions !== 1) {
                  throw new RumbleError(
                    "Only one-dimensional arrays are supported for default object implementation",
                  );
                }
                isArray = true;
              }
            }

            if (isEnumSchema(column)) {
              const enumImpl = enumImplementer({
                enumColumn: column,
              });

              acc[key] = t.field({
                type: isArray ? [enumImpl] : enumImpl,
                resolve: (element) => (element as any)[key],
                nullable: !column.notNull,
              });
            } else {
              acc[key] = buildPothosResponseTypeFromGraphQLType({
                builder: t,
                sqlType: column.getSQLType() as PossibleSQLType,
                fieldName: key,
                nullable: !column.notNull,
                isArray,
              });
            }
            return acc;
          },
          {} as Record<
            keyof typeof columns,
            | ReturnType<typeof buildPothosResponseTypeFromGraphQLType>
            | ReturnType<typeof t.field>
          >,
        );

        const relations = Object.entries(tableSchema.relations ?? {}).reduce(
          (acc, [key, value]) => {
            const targetTsName = (value as any).targetTableName as string;
            const relationSchema = tableHelper({
              db,
              table: targetTsName,
            });
            const WhereArg = whereArgImplementer({
              dbName: relationSchema.dbName,
            });
            const OrderArg = orderArgImplementer({
              dbName: relationSchema.dbName,
            });
            const relationTablePubSub = makePubSubInstance({
              table: relationSchema.tsName as any,
            });

            // many relations will return an empty array so we just don't set them nullable
            let nullable = false;
            let isMany = true;
            let filterSpecifier = "many";
            if (is(value, One)) {
              isMany = false;
              nullable =
                value.optional ||
                !value.sourceColumns.every(
                  // drizzle 1.0 rc.5+ wraps relation columns in a
                  // RelationsBuilderColumn whose column sits at `_.column`
                  (column) => ((column as any)._?.column ?? column).notNull,
                );
              filterSpecifier = "single";
            }

            const subscribe = (subscriptions: any, _element: any) => {
              relationTablePubSub.registerOnInstance({
                instance: subscriptions,
                action: "created",
              });
              relationTablePubSub.registerOnInstance({
                instance: subscriptions,
                action: "removed",
              });
            };

            // in case the user wants to overwrite a field
            // we want to merge with our stuff in case the user
            // did not specify it themselves
            if (userAdjustments[key]) {
              const { params, creatorFunction, configObject } = configMap.get(
                userAdjustments[key],
              )!;

              if (typeof configObject.nullable !== "boolean") {
                configObject.nullable = nullable;
              }

              if (typeof configObject.subscribe !== "function") {
                configObject.subscribe = subscribe;
              }

              userAdjustments[key] = creatorFunction.bind(t)(...params);
              return acc;
            }

            const SearchArg = isMany
              ? searchArgImplementer({ dbName: relationSchema.dbName })
              : undefined;

            const args = {
              where: t.arg({ type: WhereArg, required: false }),
              orderBy: t.arg({ type: OrderArg, required: false }),
              ...(isMany
                ? {
                    offset: t.arg.int({ required: false }),
                    limit: t.arg.int({ required: false }),
                  }
                : {}),
              ...(SearchArg
                ? { search: t.arg({ type: SearchArg, required: false }) }
                : {}),
            };

            (acc as any)[key] = t.relation(
              key as any,
              {
                args,
                subscribe,
                nullable,
                description: `Get the ${pluralize.plural(relationSchema.tsName)} related to this ${pluralize.singular(tableSchema.tsName)}`,
                query: async (args: any, ctx: any) => {
                  // transform null prototyped object
                  args = JSON.parse(JSON.stringify(args));

                  // the client may only filter and sort by what it may read
                  const guarded = await guardFilterInput(
                    ctx.abilities,
                    relationSchema.tsName,
                    readAction,
                    { where: args.where, orderBy: args.orderBy },
                  );
                  if (args.where) args.where = guarded.where;
                  if (args.orderBy) args.orderBy = guarded.orderBy;

                  if (isMany) {
                    adjustQueryArgsForSearch({
                      search,
                      searchColumns,
                      args,
                      tableSchema: relationSchema,
                      abilities:
                        await ctx.abilities[relationSchema.tsName].filter(
                          readAction,
                        ),
                    });
                  }

                  // only the related rows exposing the columns the relation
                  // joins on belong to the row
                  const joined = await relationExposure(
                    ctx.abilities,
                    relationSchema.tsName,
                    readAction,
                    relationColumnKeys(
                      db,
                      relationSchema.tsName,
                      (value as any).targetColumns,
                    ),
                  );

                  const filter = (
                    await ctx.abilities[relationSchema.tsName].filter(
                      readAction,
                    )
                  ).merge({
                    where: joined.length
                      ? {
                          AND: [...(args.where ? [args.where] : []), ...joined],
                        }
                      : args.where,
                    limit: args.limit,
                    extras: args.extras,
                  }).query[filterSpecifier];

                  if (args.offset) {
                    (filter as any).offset = args.offset;
                  }

                  if (args.orderBy) {
                    (filter as any).orderBy = args.orderBy;
                  }

                  return filter;
                },
              } as any,
            ) as any;
            return acc;
          },
          {} as Record<
            keyof typeof tableSchema.relations,
            ReturnType<typeof buildPothosResponseTypeFromGraphQLType>
          >,
        );

        if (search?.enabled) {
          if (fields.search_distance) {
            throw new Error(
              "Reserved field name 'search_distance' found on " +
                tableSchema.tsName +
                ". If search is enabled, the 'search_distance' field is automatically added and cannot be defined manually.",
            );
          }

          fields.search_distance = t.float({
            description:
              "The search distance of the object. If a search is provided, this field will be populated with the search distance.",
            nullable: true,
            resolve: (parent, _args, _ctx, _info) =>
              (parent as any).search_distance,
          });
        }

        return {
          ...fields,
          ...relations,
          ...userAdjustments,
        };
      },
      isMasked: (context, row) =>
        abilityBuilder._.isMasked((context as any).abilities, row),
    });
  };
};
