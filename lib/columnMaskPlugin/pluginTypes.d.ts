import type {
  FieldNullability,
  InputFieldMap,
  SchemaTypes,
  TypeParam,
} from "@pothos/core";
import type { ColumnMaskPlugin } from "./columnMaskPlugin";
import type {
  columnMaskPluginName,
  IsMasked,
  isMaskedKey,
  MaskColumns,
  MaskPrimaryKeys,
  MaskRelations,
  maskColumnsActionKey,
  maskColumnsKey,
  maskPrimaryKeysKey,
  maskRelationsKey,
} from "./maskTypes";

declare global {
  export namespace PothosSchemaTypes {
    export interface Plugins<Types extends SchemaTypes> {
      [columnMaskPluginName]: ColumnMaskPlugin<Types>;
    }

    export interface ObjectTypeOptions<Types extends SchemaTypes, Shape> {
      [maskColumnsKey]?: MaskColumns<Types["Context"]>;
      [isMaskedKey]?: IsMasked<Types["Context"]>;
      [maskPrimaryKeysKey]?: MaskPrimaryKeys<Types["Context"]>;
      [maskRelationsKey]?: MaskRelations<Types["Context"]>;
    }

    export interface FieldOptions<
      Types extends SchemaTypes,
      ParentShape,
      Type extends TypeParam<Types>,
      Nullable extends FieldNullability<Type>,
      Args extends InputFieldMap,
      ResolveShape,
      ResolveReturnShape,
    > {
      [maskColumnsActionKey]?: string;
    }
  }
}
