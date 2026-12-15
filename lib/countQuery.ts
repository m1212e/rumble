import { count } from "drizzle-orm";
import pluralize from "pluralize";
import { guardFilterInput } from "./abilityBuilder";
import type { WhereArgImplementerType } from "./args/whereArg";
import { assertFirstEntryExists } from "./helpers/asserts";
import { mapNullFieldsToUndefined } from "./helpers/mapNullFieldsToUndefined";
import { deepSetProto } from "./helpers/protoMapper";
import { tableHelper } from "./helpers/tableHelpers";
import type { MakePubSubInstanceType } from "./pubsub";
import type {
  DrizzleInstance,
  TableRelationNames,
} from "./types/drizzleInstanceType";
import { RumbleErrorSafe } from "./types/rumbleError";
import type {
  CustomRumblePothosConfig,
  RumbleInput,
} from "./types/rumbleInput";
import type { SchemaBuilderType } from "./types/schemaBuilderType";

export const createCountQueryImplementer = <
  UserContext extends Record<string, any>,
  DB extends DrizzleInstance,
  RequestEvent extends Record<string, any>,
  Action extends string,
  PothosConfig extends CustomRumblePothosConfig,
  Schema extends Record<string, any>,
>({
  db,
  schemaBuilder,
  whereArgImplementer,
  makePubSubInstance,
}: RumbleInput<UserContext, DB, RequestEvent, Action, PothosConfig, Schema> & {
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
  makePubSubInstance: MakePubSubInstanceType<
    UserContext,
    DB,
    RequestEvent,
    Action,
    PothosConfig
  >;
}) => {
  return <TableName extends TableRelationNames<DB>>({
    table,
    listAction = "read" as Action,
    isAllowed,
  }: {
    /**
     * The table for which to implement the count query
     */
    table: TableName;
    /**
     * Which action should be used for listing many entities
     * @default "read"
     */
    listAction?: Action;
    /**
     * Optional function to check if the query is allowed
     */
    isAllowed?: (context: UserContext) => boolean | Promise<boolean>;
  }) => {
    const WhereArg = whereArgImplementer({
      table: table,
    });
    const { registerOnInstance } = makePubSubInstance({ table: table });

    const tableSchema = tableHelper({
      db,
      table,
    });

    return schemaBuilder.queryFields((t) => {
      return {
        [`${pluralize.plural(String(table))}Count`]: t.field({
          type: "Int",
          nullable: false,
          smartSubscription: true,
          description: `Count all ${pluralize.plural(String(table))}`,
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
          args: {
            where: t.arg({ type: WhereArg, required: false }),
          },
          resolve: async (_root, executorArgs, ctx, _info) => {
            if (isAllowed && !(await isAllowed(ctx))) {
              throw new RumbleErrorSafe("Not allowed to perform this action");
            }

            // The executor memoizes arguments, so every re-run of a live query
            // gets the args object of its first run: guard a copy, or the
            // guarded where would be guarded again on every change.
            const args = { ...executorArgs };
            deepSetProto(args);

            // the client may only filter by what it may read
            const guarded = await guardFilterInput(
              ctx.abilities,
              String(table),
              listAction,
              { where: args.where },
            );
            if (args.where) args.where = guarded.where;

            return (db as any)
              .select({ count: count() })
              .from(tableSchema.table)
              .where(
                (await ctx.abilities[table].filter(listAction)).merge(
                  mapNullFieldsToUndefined(args) as any,
                ).sql.where,
              )
              .then(assertFirstEntryExists)
              .then((r: any) => r.count);
          },
        }),
      };
    });
  };
};
