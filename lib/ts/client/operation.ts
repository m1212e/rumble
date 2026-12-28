// Writes the GraphQL text of a request, after the schema the generated client
// ships.

import { capitalize } from "es-toolkit";
import type {
  IntrospectionField,
  IntrospectionInputValue,
  IntrospectionQuery,
} from "graphql";
import { eachItem, READERS, type Read, readFields } from "./answers";
import { nameOf, type Types, typesOf, typeToString } from "./schemaTypes";
import { givenEntries, toVariable } from "./variables";

/**
 * The key of a field's arguments in a selection.
 */
export const argsKey = "__args";

type Selection = Record<string, any>;

/**
 * The text of a field, and how to read its answer if JSON has another form for
 * it.
 */
type WrittenField = { text: string; read?: Read };

/**
 * The fields to ask for, with the id field where the type has one, at every
 * depth. The caller's selection, which is often shared, stays as it is.
 */
function selectedFields(
  selection: Selection,
  fields: readonly IntrospectionField[],
  idField?: string,
): [string, any][] {
  const selected = Object.entries(selection).filter(
    ([key, value]) => key !== argsKey && value,
  );

  const addsId =
    idField &&
    selection[idField] === undefined &&
    fields.some((f) => f.name === idField);

  return addsId ? [[idField, true], ...selected] : selected;
}

/**
 * Writes the fields of one operation and collects the variables they need.
 */
class OperationWriter {
  readonly variables: Record<string, any> = {};

  /**
   * The variables with their types, as the head of the operation lists them.
   */
  readonly declarations: string[] = [];

  readonly #types: Types;

  /**
   * The field to add to every selection of a type that has it.
   */
  readonly #idField?: string;

  constructor(types: Types, idField?: string) {
    this.#types = types;
    this.#idField = idField;
  }

  field(field: IntrospectionField, selection?: Selection): WrittenField {
    const text = field.name + this.#args(field, selection?.[argsKey]);
    const name = nameOf(field.type);
    if (READERS[name]) {
      return { text, read: eachItem(READERS[name]) };
    }

    const type = this.#types.get(name);
    if (!selection || (type?.kind !== "OBJECT" && type?.kind !== "INTERFACE")) {
      return { text };
    }

    const { lines, read } = this.#selection(selection, type.fields);
    return { text: `${text} {\n${lines.join("\n")}\n}`, read };
  }

  #selection(selection: Selection, fields: readonly IntrospectionField[]) {
    const readers: [string, Read][] = [];
    const selected = selectedFields(selection, fields, this.#idField);
    const lines = selected.map(([key, value]) => {
      const child = fields.find((f) => f.name === key);
      if (!child) {
        // `__typename`; the API refuses other names
        return key;
      }

      const { text, read } = this.field(
        child,
        typeof value === "object" ? value : undefined,
      );

      if (read) {
        readers.push([key, read]);
      }

      return text;
    });

    return { lines, read: readFields(readers) };
  }

  #args(field: IntrospectionField, args: object = {}) {
    const written = givenEntries(args).map(([key, value]) => {
      const arg = field.args.find((a) => a.name === key);
      if (!arg) {
        throw new Error(
          `Argument ${key} not found in field args list ${JSON.stringify(field.args.map((a) => a.name))}`,
        );
      }

      return this.#variable(value, arg);
    });

    return written.length > 0 ? `(${written.join(", ")})` : "";
  }

  /**
   * Declares a variable for an argument, numbered when its name is taken.
   */
  #variable(value: unknown, arg: IntrospectionInputValue) {
    let name = arg.name;
    for (let i = 1; name in this.variables; i++) {
      name = `${arg.name}${i}`;
    }

    this.variables[name] = toVariable(value, arg.type, this.#types);
    this.declarations.push(`$${name}: ${typeToString(arg.type)}`);
    return `${arg.name}: $${name}`;
  }
}

/**
 * Builds the operation for one root field. `read` turns the field's answer
 * into the result, with a `Date` or a `bigint` for what JSON can't hold.
 */
export function makeOperation({
  operationVerb,
  queryName,
  schema,
  input,
  autoIncludeIdField,
}: {
  operationVerb: "query" | "subscription" | "mutation";
  queryName: string;
  schema: IntrospectionQuery;
  input?: Selection;
  autoIncludeIdField?: string;
}): { operationString: string; variables: Record<string, any>; read: Read } {
  const root = typesOf(schema).get(
    schema.__schema[`${operationVerb}Type`]?.name ?? "",
  );
  const field =
    root?.kind === "OBJECT" && root.fields.find((f) => f.name === queryName);

  if (!field) {
    throw new Error(`The API has no ${operationVerb} ${queryName}`);
  }

  const writer = new OperationWriter(typesOf(schema), autoIncludeIdField);
  const { text, read = (value) => value } = writer.field(field, input);

  const { variables, declarations } = writer;
  const declared = declarations.length ? `(${declarations.join(", ")})` : "";
  const name = `${capitalize(queryName)}${capitalize(operationVerb)}`;

  return {
    operationString: `${operationVerb} ${name}${declared} { ${text} }`,
    variables,
    read,
  };
}
