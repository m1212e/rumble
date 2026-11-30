import {
  BasePlugin,
  isThenable,
  type PothosOutputFieldConfig,
  type SchemaTypes,
} from "@pothos/core";
import type { GraphQLFieldResolver } from "graphql";
import { objectTypeOptionsOfField } from "../helpers/objectTypeOptions";
import { registerPluginOnce } from "../helpers/registerPlugin";
import {
  columnMaskPluginName,
  type IsMasked,
  isMaskedKey,
  type MaskColumns,
  type MaskPrimaryKeys,
  type MaskRelations,
  maskColumnsActionKey,
  maskColumnsKey,
  maskPrimaryKeysKey,
  maskRelationsKey,
} from "./maskTypes";

export class ColumnMaskPlugin<
  Types extends SchemaTypes,
> extends BasePlugin<Types> {
  override wrapResolve(
    resolver: GraphQLFieldResolver<unknown, Types["Context"], object>,
    fieldConfig: PothosOutputFieldConfig<Types>,
  ): GraphQLFieldResolver<unknown, Types["Context"], object> {
    return this.maskParent(
      this.maskResult(
        this.maskRelation(
          this.maskPrimaryKey(resolver, fieldConfig),
          fieldConfig,
        ),
        fieldConfig,
      ),
      fieldConfig,
    );
  }

  // Fields returning the type mask its rows (see `maskResult`), but rows can
  // reach it without such a field, e.g. returned through a union or an
  // interface. Pothos only reloads rows lacking a column, so a row with all
  // its columns would be read unmasked: each field masks its parent first.
  // Masking a row twice is a no-op.
  private maskParent(
    resolver: GraphQLFieldResolver<unknown, Types["Context"], object>,
    fieldConfig: PothosOutputFieldConfig<Types>,
  ): GraphQLFieldResolver<unknown, Types["Context"], object> {
    const options = this.buildCache.getTypeConfig(fieldConfig.parentType)
      .pothosOptions as {
      [maskColumnsKey]?: MaskColumns<Types["Context"]>;
      [isMaskedKey]?: IsMasked<Types["Context"]>;
    };
    const maskColumns = options[maskColumnsKey];
    const isMasked = options[isMaskedKey];
    if (!maskColumns || !isMasked) return resolver;

    return (parent, args, context, info) => {
      const pending =
        parent != null &&
        typeof parent === "object" &&
        !isMasked(context, parent)
          ? maskColumns({ context, entities: [parent] })
          : undefined;
      return pending
        ? pending.then(() => resolver(parent, args, context, info))
        : resolver(parent, args, context, info);
    };
  }

  // The rows of a relation are loaded by the database joining on the row's
  // columns, whether or not the caller may read them. If masking hid those
  // columns, the relation reveals what they would, so it resolves to nothing.
  private maskRelation(
    resolver: GraphQLFieldResolver<unknown, Types["Context"], object>,
    fieldConfig: PothosOutputFieldConfig<Types>,
  ): GraphQLFieldResolver<unknown, Types["Context"], object> {
    const relations = (
      this.buildCache.getTypeConfig(fieldConfig.parentType).pothosOptions as {
        [maskRelationsKey]?: MaskRelations<Types["Context"]>;
      }
    )[maskRelationsKey];
    const relation = relations?.fields[fieldConfig.name];
    if (!relations || !relation) return resolver;

    return (parent, args, context, info) =>
      relations.isHidden(context, parent as object, relation.sourceColumns)
        ? relation.many
          ? []
          : null
        : resolver(parent, args, context, info);
  }

  // Masking keeps primary keys on the row, the fields returning them hide them.
  // Pothos reloads rows by their primary key, e.g. a mutation returning
  // `db.update(users).returning()` selected as `{ id firstName }` where only
  // `firstName` is granted: pothos queries `where id in (row.id)` and matches
  // the result by `row.id`. Cleared on the row, that is `id in (undefined)`
  // and fails with "Model users(undefined) not found".
  private maskPrimaryKey(
    resolver: GraphQLFieldResolver<unknown, Types["Context"], object>,
    fieldConfig: PothosOutputFieldConfig<Types>,
  ): GraphQLFieldResolver<unknown, Types["Context"], object> {
    const primaryKeys = (
      this.buildCache.getTypeConfig(fieldConfig.parentType).pothosOptions as {
        [maskPrimaryKeysKey]?: MaskPrimaryKeys<Types["Context"]>;
      }
    )[maskPrimaryKeysKey];
    if (!primaryKeys?.fields.includes(fieldConfig.name)) return resolver;

    return (parent, args, context, info) =>
      primaryKeys.isHidden(context, parent as object)
        ? null
        : resolver(parent, args, context, info);
  }

  private maskResult(
    resolver: GraphQLFieldResolver<unknown, Types["Context"], object>,
    fieldConfig: PothosOutputFieldConfig<Types>,
  ): GraphQLFieldResolver<unknown, Types["Context"], object> {
    const maskColumns = objectTypeOptionsOfField(
      this.buildCache,
      fieldConfig,
    )?.[maskColumnsKey] as MaskColumns<Types["Context"]> | undefined;
    if (!maskColumns) return resolver;
    const action = (
      fieldConfig.pothosOptions as { [maskColumnsActionKey]?: string }
    )[maskColumnsActionKey];

    const mask = (value: unknown, context: Types["Context"]): unknown => {
      if (value == null) return value;
      // graphql-js accepts lists of promises, the rows are masked once resolved
      if (Array.isArray(value) && value.some(isThenable)) {
        return Promise.all(value).then((rows) => mask(rows, context));
      }
      const pending = maskColumns({
        context,
        entities: Array.isArray(value) ? value : [value],
        action,
      });
      return pending ? pending.then(() => value) : value;
    };

    return (parent, args, context, info) => {
      const resolved = resolver(parent, args, context, info);
      return isThenable(resolved)
        ? resolved.then((value) => mask(value, context))
        : mask(resolved, context);
    };
  }
}

export function registerColumnMaskPlugin() {
  registerPluginOnce(columnMaskPluginName, ColumnMaskPlugin);
}
