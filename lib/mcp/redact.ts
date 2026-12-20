import {
  type DocumentNode,
  type FieldNode,
  type FragmentDefinitionNode,
  type GraphQLAbstractType,
  type GraphQLNamedType,
  type GraphQLObjectType,
  type GraphQLSchema,
  getNamedType,
  isAbstractType,
  isEnumType,
  isObjectType,
  type OperationDefinitionNode,
  type SelectionSetNode,
} from "graphql";
import { type DataPolicy, REDACTED } from "./policy";
import { fieldNodes, fragmentsOf } from "./selections";

/** Any JSON value a GraphQL result holds. */
export type ResultValue =
  | null
  | undefined
  | string
  | number
  | boolean
  | ResultValue[]
  | { [key: string]: ResultValue };

type ResultObject = { [key: string]: ResultValue };

/** Whether a result value is an object (a selection's answer) rather than a scalar or a list. */
function isRecord(value: ResultValue): value is ResultObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * A redacted leaf: `null` stays `null` (so "nothing stored" stays visible), an empty list stays
 * empty, anything else becomes `[redacted]`.
 */
function redactLeaf(value: ResultValue): ResultValue {
  if (value === null || value === undefined) return value;
  if (Array.isArray(value) && value.length === 0) return value;
  return REDACTED;
}

/** A count by a redacted attribute: `<5` for a group small enough to point at people. */
function aggregateLeaf({
  policy,
  value,
}: {
  policy: DataPolicy;
  value: ResultValue;
}): ResultValue {
  if (Array.isArray(value))
    return value.map((item) => aggregateLeaf({ policy, value: item }));
  if (typeof value === "number" && value > 0 && value < policy.minGroupSize) {
    return policy.smallGroup;
  }
  return value;
}

/** Values that cannot carry anything about a person: enums, Booleans, numbers and ids. */
function harmlessScalar(type: GraphQLNamedType) {
  return (
    isEnumType(type) || ["Boolean", "Int", "Float", "ID"].includes(type.name)
  );
}

/**
 * A leaf as an assistant may read it. A mutation's plain answer is not classified: it is shown
 * when it cannot carry anything about a person, and redacted otherwise.
 */
function leafAsShown({
  policy,
  type,
  fieldName,
  fieldType,
  value,
}: {
  policy: DataPolicy;
  type: GraphQLObjectType;
  fieldName: string;
  fieldType: GraphQLNamedType;
  value: ResultValue;
}) {
  if (type.name === "Mutation")
    return harmlessScalar(fieldType) ? value : redactLeaf(value);
  const fieldClass = policy.classify({ typeName: type.name, fieldName });
  if (fieldClass === "visible") return value;
  return fieldClass === "aggregate"
    ? aggregateLeaf({ policy, value })
    : redactLeaf(value);
}

/** Applies `fn` to every object of a (possibly nested) list, or to the object itself. */
function eachObject(value: ResultValue, fn: (object: ResultObject) => void) {
  if (Array.isArray(value)) {
    for (const item of value) eachObject(item, fn);
  } else if (isRecord(value)) {
    fn(value);
  }
}

interface Walk {
  policy: DataPolicy;
  schema: GraphQLSchema;
  fragments: Map<string, FragmentDefinitionNode>;
}

/**
 * An interface's or union's answer, redacted entry by entry as the type its `__typename` names.
 * An entry that does not name one of the possible types is redacted whole: what it holds cannot
 * be told apart.
 */
function redactAbstract({
  walk,
  selectionSet,
  type,
  value,
}: {
  walk: Walk;
  selectionSet: SelectionSetNode;
  type: GraphQLAbstractType;
  value: ResultValue;
}): ResultValue {
  if (Array.isArray(value))
    return value.map((item) =>
      redactAbstract({ walk, selectionSet, type, value: item }),
    );
  if (!isRecord(value)) return value;
  const typeName = value.__typename;
  const concrete =
    typeof typeName === "string" ? walk.schema.getType(typeName) : undefined;
  if (!isObjectType(concrete) || !walk.schema.isSubType(type, concrete)) {
    return REDACTED;
  }
  redactSelection({ walk, selectionSet, type: concrete, object: value });
  return value;
}

/** A field's answer below an object, interface or union, redacted along its selection. */
function redactNested({
  walk,
  selectionSet,
  fieldType,
  value,
}: {
  walk: Walk;
  selectionSet: SelectionSetNode;
  fieldType: GraphQLObjectType | GraphQLAbstractType;
  value: ResultValue;
}): ResultValue {
  if (isAbstractType(fieldType)) {
    return redactAbstract({ walk, selectionSet, type: fieldType, value });
  }
  eachObject(value, (child) =>
    redactSelection({ walk, selectionSet, type: fieldType, object: child }),
  );
  return value;
}

/** What an assistant reads of one selected field's answer. */
function shownValue({
  walk,
  node,
  type,
  value,
}: {
  walk: Walk;
  node: FieldNode;
  type: GraphQLObjectType;
  value: ResultValue;
}): ResultValue {
  const fieldName = node.name.value;
  const field = type.getFields()[fieldName];
  // Validation would have refused an unknown field; never let its answer through.
  if (!field) return redactLeaf(value);
  const fieldType = getNamedType(field.type);
  if (isObjectType(fieldType) || isAbstractType(fieldType)) {
    // validation wants a selection on these; without one nothing is let through
    return node.selectionSet
      ? redactNested({
          walk,
          selectionSet: node.selectionSet,
          fieldType,
          value,
        })
      : redactLeaf(value);
  }
  return leafAsShown({
    policy: walk.policy,
    type,
    fieldName,
    fieldType,
    value,
  });
}

function redactField({
  walk,
  node,
  type,
  object,
}: {
  walk: Walk;
  node: FieldNode;
  type: GraphQLObjectType;
  object: ResultObject;
}) {
  const key = node.alias?.value ?? node.name.value;
  if (node.name.value === "__typename" || !(key in object)) return;
  object[key] = shownValue({ walk, node, type, value: object[key] });
}

function redactSelection({
  walk,
  selectionSet,
  type,
  object,
}: {
  walk: Walk;
  selectionSet: SelectionSetNode;
  type: GraphQLObjectType;
  object: ResultObject;
}) {
  for (const node of fieldNodes({
    selectionSet,
    fragments: walk.fragments,
    schema: walk.schema,
    type,
  })) {
    redactField({ walk, node, type, object });
  }
}

/**
 * Redacts a GraphQL result in place, field by field, following the operation's own selection: a
 * leaf the policy does not show is replaced by `[redacted]`, a count by a redacted attribute below
 * the minimum group size by `<5`.
 */
export function redactResult({
  policy,
  schema,
  document,
  operation,
  data,
}: {
  policy: DataPolicy;
  schema: GraphQLSchema;
  document: DocumentNode;
  operation: OperationDefinitionNode;
  data: ResultObject;
}) {
  const rootType =
    operation.operation === "mutation"
      ? schema.getMutationType()
      : schema.getQueryType();
  if (!rootType) return data;
  const walk: Walk = { policy, schema, fragments: fragmentsOf(document) };
  redactSelection({
    walk,
    selectionSet: operation.selectionSet,
    type: rootType,
    object: data,
  });
  return data;
}
