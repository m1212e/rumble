import {
  type DocumentNode,
  type FieldNode,
  type FragmentDefinitionNode,
  type GraphQLObjectType,
  type GraphQLSchema,
  isAbstractType,
  isObjectType,
  Kind,
  type NamedTypeNode,
  type SelectionSetNode,
} from "graphql";

/** The document's fragments by name. */
export function fragmentsOf(document: DocumentNode) {
  return new Map(
    document.definitions
      .filter(
        (definition): definition is FragmentDefinitionNode =>
          definition.kind === Kind.FRAGMENT_DEFINITION,
      )
      .map((definition) => [definition.name.value, definition]),
  );
}

/** Whether a fragment with this type condition applies to an object of `type`. */
function appliesTo({
  schema,
  type,
  condition,
}: {
  schema: GraphQLSchema;
  type: GraphQLObjectType;
  condition: NamedTypeNode | undefined;
}) {
  if (!condition) return true;
  const conditionType = schema.getType(condition.name.value);
  if (conditionType === type) return true;
  return (
    !!conditionType &&
    isAbstractType(conditionType) &&
    schema.isSubType(conditionType, type)
  );
}

/**
 * The fields a selection set selects on an object of `type`, with the fragments that apply to
 * it spread in place.
 */
export function* fieldNodes({
  selectionSet,
  fragments,
  schema,
  type,
}: {
  selectionSet: SelectionSetNode;
  fragments: Map<string, FragmentDefinitionNode>;
  schema: GraphQLSchema;
  type: GraphQLObjectType;
}): Generator<FieldNode> {
  for (const selection of selectionSet.selections) {
    if (selection.kind === Kind.FIELD) {
      yield selection;
      continue;
    }
    const fragment =
      selection.kind === Kind.INLINE_FRAGMENT
        ? selection
        : fragments.get(selection.name.value);
    if (
      fragment &&
      appliesTo({ schema, type, condition: fragment.typeCondition })
    ) {
      yield* fieldNodes({
        selectionSet: fragment.selectionSet,
        fragments,
        schema,
        type,
      });
    }
  }
}

/** The object types a field's answer can be: itself, or every member of an interface or union. */
export function objectTypesOf({
  schema,
  type,
}: {
  schema: GraphQLSchema;
  type: unknown;
}): readonly GraphQLObjectType[] {
  if (isAbstractType(type)) return schema.getPossibleTypes(type);
  return isObjectType(type) ? [type] : [];
}

/** Whether a selection asks for `__typename` under its own name. */
export function selectsTypename(selectionSet: SelectionSetNode) {
  return selectionSet.selections.some(
    (selection) =>
      selection.kind === Kind.FIELD &&
      selection.name.value === "__typename" &&
      !selection.alias,
  );
}
