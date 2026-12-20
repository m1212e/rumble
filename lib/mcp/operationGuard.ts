import {
  type DocumentNode,
  type FieldNode,
  type FragmentDefinitionNode,
  type GraphQLArgument,
  type GraphQLField,
  type GraphQLInputObjectType,
  type GraphQLObjectType,
  type GraphQLSchema,
  getArgumentValues,
  getNamedType,
  getVariableValues,
  isAbstractType,
  isEnumType,
  isInputObjectType,
  isObjectType,
  Kind,
  type OperationDefinitionNode,
  type SelectionSetNode,
  type VariableValues,
} from "graphql";
import type { DataPolicy } from "./policy";
import {
  fieldNodes,
  fragmentsOf,
  objectTypesOf,
  selectsTypename,
} from "./selections";

/**
 * What an assistant may ask by, before the operation runs.
 *
 * The answers are redacted (`redact.ts`), but a question can give away what an answer hides:
 * `users(where: { familyName: { like: "M%" } })` answers ids only, yet tells whether someone
 * called M… is there, and narrowing the pattern spells out the name. So only fields the
 * policy shows may be filtered, sorted or searched by, and free-form arguments (a name
 * search, an entry code) only where the policy allows them (`freeArgumentAllowed`).
 */

const WHERE_SUFFIX = "WhereInputArgument";
const ORDER_SUFFIX = "OrderInputArgument";

/** Scalars an argument may always carry: they cannot spell out anything about a person. */
const PLAIN_SCALARS = new Set([
  "ID",
  "Int",
  "Float",
  "Boolean",
  "Date",
  "DateTime",
]);

/** rumble's paging arguments. */
const PAGING = new Set(["limit", "offset"]);

/** The keys that combine filters of the same entity. */
const COMBINATORS = new Set(["AND", "OR", "NOT"]);

interface Guard {
  policy: DataPolicy;
  schema: GraphQLSchema;
  fragments: Map<string, FragmentDefinitionNode>;
  variableValues: VariableValues;
  problems: string[];
}

const entitiesBySchema = new WeakMap<
  GraphQLSchema,
  Map<string, GraphQLObjectType[]>
>();

/**
 * The object types each rumble `where` / `orderBy` input filters or sorts, read off the fields
 * taking it. rumble names the inputs after the table (`UsersWhereInputArgument`) and the
 * objects after their `refName` (`User`), so the names cannot tell. A table with several objects
 * has several entries.
 */
/** Notes the input arguments `field` takes as filtering or sorting what it answers. */
function recordArguments({
  schema,
  field,
  entities,
}: {
  schema: GraphQLSchema;
  field: GraphQLField<unknown, unknown>;
  entities: Map<string, GraphQLObjectType[]>;
}) {
  const answers = objectTypesOf({ schema, type: getNamedType(field.type) });
  const inputs = field.args
    .map((arg) => getNamedType(arg.type))
    .filter(isInputObjectType);
  for (const input of inputs) {
    const known = entities.get(input.name) ?? [];
    const added = answers.filter((entity) => !known.includes(entity));
    if (added.length > 0) entities.set(input.name, [...known, ...added]);
  }
}

function entitiesByInput(schema: GraphQLSchema) {
  const cached = entitiesBySchema.get(schema);
  if (cached) return cached;
  const entities = new Map<string, GraphQLObjectType[]>();
  const objects = Object.values(schema.getTypeMap())
    .filter(isObjectType)
    .filter((type) => !type.name.startsWith("__"));
  for (const field of objects.flatMap((type) =>
    Object.values(type.getFields()),
  )) {
    recordArguments({ schema, field, entities });
  }
  entitiesBySchema.set(schema, entities);
  return entities;
}

/**
 * The entities a rumble `where` / `orderBy` input belongs to: undefined when the input is none,
 * an empty list when it is one but no field takes it, so nothing can tell what it filters.
 */
function entitiesOf({
  schema,
  inputType,
  suffix,
}: {
  schema: GraphQLSchema;
  inputType: unknown;
  suffix: string;
}) {
  if (!isInputObjectType(inputType) || !inputType.name.endsWith(suffix))
    return undefined;
  return {
    entities: entitiesByInput(schema).get(inputType.name) ?? [],
    inputType,
  };
}

/** The problem with a filter or sorting no field takes as an argument. */
function unknownEntity(path: string) {
  return `${path}: this filter cannot be checked, no list takes it`;
}

function isVisible({
  guard,
  entity,
  field,
}: {
  guard: Guard;
  entity: GraphQLObjectType;
  field: string;
}) {
  return (
    guard.policy.classify({ typeName: entity.name, fieldName: field }) ===
    "visible"
  );
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Checks a `where` value against its entity, descending into relations and AND / OR / NOT. */
function checkWhere({
  guard,
  entity,
  inputType,
  value,
  path,
}: {
  guard: Guard;
  entity: GraphQLObjectType;
  inputType: GraphQLInputObjectType;
  value: unknown;
  path: string;
}) {
  const filters = Array.isArray(value) ? value : [value];
  for (const filter of filters.filter(isRecord)) {
    for (const [key, condition] of Object.entries(filter)) {
      if (condition === undefined) continue;
      if (COMBINATORS.has(key)) {
        checkWhere({ guard, entity, inputType, value: condition, path });
        continue;
      }
      checkFilterKey({ guard, entity, inputType, key, condition, path });
    }
  }
}

/** Checks a `where` against every entity its input filters; refused when none is known. */
function checkWhereOf({
  guard,
  entities,
  inputType,
  value,
  path,
}: {
  guard: Guard;
  entities: GraphQLObjectType[];
  inputType: GraphQLInputObjectType;
  value: unknown;
  path: string;
}) {
  if (entities.length === 0) {
    guard.problems.push(unknownEntity(path));
    return;
  }
  for (const entity of entities) {
    checkWhere({ guard, entity, inputType, value, path });
  }
}

/** One key of a `where`: a relation is checked against its own entity, a column must be visible. */
function checkFilterKey({
  guard,
  entity,
  inputType,
  key,
  condition,
  path,
}: {
  guard: Guard;
  entity: GraphQLObjectType;
  inputType: GraphQLInputObjectType;
  key: string;
  condition: unknown;
  path: string;
}) {
  const keyType = inputType.getFields()[key]?.type;
  const related = keyType
    ? entitiesOf({
        schema: guard.schema,
        inputType: getNamedType(keyType),
        suffix: WHERE_SUFFIX,
      })
    : undefined;
  if (related) {
    checkWhereOf({
      guard,
      ...related,
      value: condition,
      path: `${path}.${key}`,
    });
  } else if (!isVisible({ guard, entity, field: key })) {
    guard.problems.push(
      `${path}: filtering by ${entity.name}.${key} is not allowed, it is personal data`,
    );
  }
}

function checkOrder({
  guard,
  entity,
  value,
  path,
}: {
  guard: Guard;
  entity: GraphQLObjectType;
  value: unknown;
  path: string;
}) {
  for (const key of Object.keys(isRecord(value) ? value : {})) {
    if (!isVisible({ guard, entity, field: key })) {
      guard.problems.push(
        `${path}: sorting by ${entity.name}.${key} is not allowed, it is personal data`,
      );
    }
  }
}

/** The values of an enum, as the server receives them. */
function enumValues(type: unknown) {
  return isEnumType(type)
    ? type.getValues().map((value) => String(value.value ?? value.name))
    : undefined;
}

/**
 * rumble's search compares the term with table columns: those the client names in `fields`, or
 * every one its enum lists. Each has to be a field the object shows; a column the object leaves
 * out, renames or redacts refuses the search, since matching rows would tell what it holds.
 */
function checkSearch({
  guard,
  entity,
  arg,
  value,
  path,
}: {
  guard: Guard;
  entity: GraphQLObjectType;
  arg: GraphQLArgument;
  value: unknown;
  path: string;
}) {
  const searchInput = getNamedType(arg.type);
  const fieldsType = isInputObjectType(searchInput)
    ? searchInput.getFields().fields?.type
    : undefined;
  const all = fieldsType ? enumValues(getNamedType(fieldsType)) : undefined;
  if (!all) {
    guard.problems.push(
      `${path}: searching ${entity.name} is not allowed, the searched columns are unknown`,
    );
    return;
  }
  const requested = isRecord(value) ? value.fields : undefined;
  const columns = Array.isArray(requested) ? requested.map(String) : all;
  const hidden = columns.filter(
    (column) =>
      !entity.getFields()[column] ||
      !isVisible({ guard, entity, field: column }),
  );
  if (hidden.length > 0) {
    guard.problems.push(
      `${path}: searching ${entity.name} by ${hidden.join(", ")} is not allowed, it would compare the term with personal data (name the visible columns in fields)`,
    );
  }
}

/** Whether an argument is harmless whatever it holds, or one of the allowed free-form ones. */
function isHarmlessArgument({
  guard,
  parentType,
  field,
  arg,
}: {
  guard: Guard;
  parentType: GraphQLObjectType;
  field: GraphQLField<unknown, unknown>;
  arg: GraphQLArgument;
}) {
  const argType = getNamedType(arg.type);
  return (
    PAGING.has(arg.name) ||
    isEnumType(argType) ||
    PLAIN_SCALARS.has(argType.name) ||
    guard.policy.freeArgumentAllowed({
      typeName: parentType.name,
      fieldName: field.name,
      argumentName: arg.name,
    })
  );
}

/** Checks one argument a field was given. */
function checkArgument({
  guard,
  parentType,
  field,
  arg,
  value,
  path,
}: {
  guard: Guard;
  parentType: GraphQLObjectType;
  field: GraphQLField<unknown, unknown>;
  arg: GraphQLArgument;
  value: unknown;
  path: string;
}) {
  const argType = getNamedType(arg.type);
  const where = entitiesOf({
    schema: guard.schema,
    inputType: argType,
    suffix: WHERE_SUFFIX,
  });
  if (where) return checkWhereOf({ guard, ...where, value, path });
  const order = entitiesOf({
    schema: guard.schema,
    inputType: argType,
    suffix: ORDER_SUFFIX,
  });
  if (order) {
    if (order.entities.length === 0) guard.problems.push(unknownEntity(path));
    for (const entity of order.entities)
      checkOrder({ guard, entity, value, path });
    return;
  }

  const entity = getNamedType(field.type);
  const isRumbleList = field.args.some(
    (candidate) => candidate.name === "where",
  );
  if (arg.name === "search" && isRumbleList && isObjectType(entity)) {
    return checkSearch({ guard, entity, arg, value, path });
  }
  if (!isHarmlessArgument({ guard, parentType, field, arg })) {
    guard.problems.push(
      `${path}: this argument is not available to assistants, it could look up a person`,
    );
  }
}

/** The arguments a field node was given, coerced; undefined (and a problem) when they are invalid. */
function argumentsOf({
  guard,
  field,
  node,
  path,
}: {
  guard: Guard;
  field: GraphQLField<unknown, unknown>;
  node: FieldNode;
  path: string;
}) {
  try {
    return getArgumentValues(field, node, guard.variableValues);
  } catch (error) {
    guard.problems.push(
      `${path}: ${error instanceof Error ? error.message : "invalid arguments"}`,
    );
    return undefined;
  }
}

/** Checks the arguments one field node was given. */
function checkFieldArguments({
  guard,
  type,
  field,
  node,
  path,
}: {
  guard: Guard;
  type: GraphQLObjectType;
  field: GraphQLField<unknown, unknown>;
  node: FieldNode;
  path: string;
}) {
  const args = argumentsOf({ guard, field, node, path });
  for (const arg of field.args) {
    const value = args?.[arg.name];
    if (value === undefined || value === null) continue;
    checkArgument({
      guard,
      parentType: type,
      field,
      arg,
      value,
      path: `${path}(${arg.name})`,
    });
  }
}

/** Checks what is selected below a field, for every object type its answer can be. */
function checkNestedSelection({
  guard,
  field,
  selectionSet,
  path,
}: {
  guard: Guard;
  field: GraphQLField<unknown, unknown>;
  selectionSet: SelectionSetNode;
  path: string;
}) {
  const fieldType = getNamedType(field.type);
  if (isAbstractType(fieldType) && !selectsTypename(selectionSet)) {
    guard.problems.push(
      `${path}: select __typename here, the answer is checked by the type of each entry`,
    );
  }
  for (const type of objectTypesOf({ schema: guard.schema, type: fieldType })) {
    checkSelection({ guard, selectionSet, type, path });
  }
}

/** Checks one selected field: whether it may be asked at all, its arguments and its selection. */
function checkField({
  guard,
  type,
  node,
  path,
}: {
  guard: Guard;
  type: GraphQLObjectType;
  node: FieldNode;
  path: string;
}) {
  const field = type.getFields()[node.name.value];
  if (!field) return;
  const fieldPath = path ? `${path}.${field.name}` : field.name;
  if (
    type === guard.schema.getQueryType() &&
    guard.policy.hiddenQueries.has(field.name)
  ) {
    guard.problems.push(
      `${fieldPath}: this query is not available to assistants`,
    );
    return;
  }
  checkFieldArguments({ guard, type, field, node, path: fieldPath });
  if (node.selectionSet) {
    checkNestedSelection({
      guard,
      field,
      selectionSet: node.selectionSet,
      path: fieldPath,
    });
  }
}

function checkSelection({
  guard,
  selectionSet,
  type,
  path,
}: {
  guard: Guard;
  selectionSet: SelectionSetNode;
  type: GraphQLObjectType;
  path: string;
}) {
  for (const node of fieldNodes({
    selectionSet,
    fragments: guard.fragments,
    schema: guard.schema,
    type,
  })) {
    checkField({ guard, type, node, path });
  }
}

/**
 * The variables `getVariableValues` coerced, as `getArgumentValues` of the same graphql version
 * takes them: graphql 17 answers `{ variableValues }`, graphql 16 `{ coerced }` (the plain map its
 * `getArgumentValues` expects). Anything else refuses the operation rather than reading the
 * arguments without their variables.
 */
export function coercedVariables(
  result: object,
): { variableValues: VariableValues } | { problems: string[] } {
  if ("errors" in result && Array.isArray(result.errors)) {
    return {
      problems: result.errors.map((error) =>
        isRecord(error) && typeof error.message === "string"
          ? error.message
          : "invalid variables",
      ),
    };
  }
  if ("variableValues" in result && isRecord(result.variableValues)) {
    // graphql 17's own shape, read through `in`
    return {
      variableValues: result.variableValues as unknown as VariableValues,
    };
  }
  if ("coerced" in result && isRecord(result.coerced)) {
    // graphql 16 passes this plain map to its getArgumentValues; the
    // types are graphql 17's, which the package is built against
    return { variableValues: result.coerced as unknown as VariableValues };
  }
  return { problems: ["The variables could not be read."] };
}

/**
 * The problems that keep an assistant's operation from running: arguments that filter, sort or
 * search by personal data, or look a person up. Empty when it may run. Expects a document that
 * passed validation, and the variables it is run with.
 */
export function argumentProblems({
  policy,
  schema,
  document,
  operation,
  variables,
}: {
  policy: DataPolicy;
  schema: GraphQLSchema;
  document: DocumentNode;
  operation: OperationDefinitionNode;
  variables: Record<string, unknown>;
}): string[] {
  const coerced = coercedVariables(
    getVariableValues(schema, operation.variableDefinitions ?? [], variables),
  );
  if ("problems" in coerced) return coerced.problems;

  const rootType =
    operation.operation === "mutation"
      ? schema.getMutationType()
      : schema.getQueryType();
  if (!rootType) return [`${operation.operation} is not supported`];

  const guard: Guard = {
    policy,
    schema,
    fragments: fragmentsOf(document),
    variableValues: coerced.variableValues,
    problems: [],
  };
  checkSelection({
    guard,
    selectionSet: operation.selectionSet,
    type: rootType,
    path: "",
  });
  return guard.problems;
}

/**
 * The single operation of `document`, or why there is none: the generic query tool runs exactly
 * one, and only queries.
 */
export function singleQueryOperation(
  document: DocumentNode,
): { operation: OperationDefinitionNode } | { problem: string } {
  const operations = document.definitions.filter(
    (definition) => definition.kind === Kind.OPERATION_DEFINITION,
  );
  const [operation] = operations;
  if (operations.length !== 1 || !operation) {
    return { problem: "The document has to contain exactly one operation." };
  }
  if (operation.operation !== "query") {
    return {
      problem: `Only queries run here, not ${operation.operation}s. Changes go through the dedicated tools.`,
    };
  }
  return { operation };
}
