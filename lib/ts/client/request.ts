import type { Client, CombinedError } from "@urql/core";
import { capitalize, isEqual, once } from "es-toolkit";
import type {
  IntrospectionInputValue,
  IntrospectionQuery,
  IntrospectionType,
} from "graphql";
import { DateResolver, DateTimeISOResolver } from "graphql-scalars";

// since svelte is optional, dub this in case the import is not available, but if it is, use the real one
let createSubscriber: typeof import("svelte/reactivity").createSubscriber =
  () => () => {};

const svelteReactivityReady: Promise<void> = import("svelte/reactivity")
  .then((m) => {
    createSubscriber = m.createSubscriber;
  })
  .catch(() => {});

import {
  filter,
  fromValue,
  lazy,
  map,
  merge,
  onEnd,
  onPush,
  onStart,
  pipe,
  type Source,
  share,
  subscribe,
  take,
  toObservable,
} from "wonka";
import type { Unsubscriber } from "./types";

type Observable = ReturnType<typeof toObservable<any>>;

/**
 * The observable as the client hands it out: `subscribe` answers something that both is the
 * unsubscribe function (Svelte's store contract, and what the types promise) and carries
 * `unsubscribe` (the observable contract wonka's `toObservable` follows).
 */
function asSubscribeable(observable: Observable) {
  return {
    ...observable,
    subscribe(next: (value: any) => void): Unsubscriber {
      const subscription = observable.subscribe(next);
      const unsubscribe = () => subscription.unsubscribe();
      return Object.assign(unsubscribe, { unsubscribe });
    },
  };
}

/**
 * Drops results whose data is deeply equal to the previously emitted one, so
 * observers are only notified when something actually changed. Errors always pass.
 * State is reset on every (re)start of the pipeline so new subscriptions still
 * receive their initial value.
 */
function dedupeResults(queryName: string) {
  return (source: Source<any>): Source<any> => {
    let hasLast = false;
    let last: unknown;
    return pipe(
      source,
      onStart(() => {
        hasLast = false;
        last = undefined;
      }),
      filter((v: any) => {
        if (v.error) return true;
        const data = v.data?.[queryName];
        if (hasLast && isEqual(last, data)) return false;
        hasLast = true;
        last = data;
        return true;
      }),
    );
  };
}

/**
 * `share`, except that a subscriber joining while the source runs gets the latest value first.
 * Plain `share` gives it nothing until the next push, so a second subscriber of a live query (or
 * one that subscribes after Svelte's subscriber started the source) saw no data until it changed.
 */
function shareLatest<T>(source: Source<T>): Source<T> {
  let running = false;
  let hasLatest = false;
  let latest: T | undefined;
  const shared = pipe(
    source,
    onStart(() => {
      running = true;
      hasLatest = false;
    }),
    onPush((v) => {
      hasLatest = true;
      latest = v;
    }),
    onEnd(() => {
      running = false;
      hasLatest = false;
      latest = undefined;
    }),
    share,
  );
  return lazy(() =>
    running && hasLatest ? merge([fromValue(latest as T), shared]) : shared,
  );
}

// TODO: this could use some refactoring and less type check disable (remove uses of any)
// TODO: the client needs tests

function typeToString(type: any): string {
  if (type.kind === "NON_NULL") return `${typeToString(type.ofType)}!`;
  if (type.kind === "LIST") return `[${typeToString(type.ofType)}]`;
  return type.name;
}

function unwrapNamedType(
  typeRef: any,
  types: readonly IntrospectionType[],
): IntrospectionType | undefined {
  let t = typeRef;
  while (t && (t.kind === "NON_NULL" || t.kind === "LIST")) t = t.ofType;
  return types.find((x) => x.name === t?.name);
}

function isCompositeKind(kind: string | undefined) {
  return kind === "OBJECT" || kind === "INTERFACE" || kind === "UNION";
}

type VarContext = {
  variables: Record<string, any>;
  declarations: string[];
  usedNames: Set<string>;
};

function allocateVarName(ctx: VarContext, baseName: string): string {
  if (!ctx.usedNames.has(baseName)) {
    ctx.usedNames.add(baseName);
    return baseName;
  }
  let i = 1;
  while (ctx.usedNames.has(`${baseName}${i}`)) i++;
  const name = `${baseName}${i}`;
  ctx.usedNames.add(name);
  return name;
}

export const argsKey = "__args";

function makeOperation({
  operationVerb,
  queryName,
  schema,
  input,
  autoIncludeIdField,
}: {
  operationVerb: "query" | "subscription" | "mutation";
  queryName: string;
  schema: IntrospectionQuery;
  input?: Record<string, any>;
  autoIncludeIdField?: string;
}) {
  const otwQueryName = `${capitalize(queryName)}${capitalize(operationVerb)}`;
  const field = schema.__schema.types
    .filter((t) => t.kind === "OBJECT")
    .find((t) => t.name === schema.__schema[`${operationVerb}Type`]!.name)!
    .fields.find((f) => f.name === queryName)!;
  const types = schema.__schema.types;

  const varCtx: VarContext = {
    variables: {},
    declarations: [],
    usedNames: new Set(),
  };

  const returnTypeIsComposite = isCompositeKind(
    unwrapNamedType(field.type, types)?.kind,
  );

  const selectionString =
    input && returnTypeIsComposite
      ? stringifySelection({
          parentTypeName: unwrapNamedType(field.type, types)!.name,
          selection: input,
          types,
          autoIncludeIdField,
          varCtx,
        })
      : "";

  const argumentString = input?.[argsKey]
    ? serializeArguments({
        args: input[argsKey],
        fieldArgs: field.args,
        types,
        varCtx,
      })
    : "";

  const varDecl = varCtx.declarations.length
    ? `(${varCtx.declarations.join(", ")})`
    : "";

  return {
    operationString: `${operationVerb} ${otwQueryName}${varDecl} { ${queryName}${argumentString} ${selectionString}}`,
    variables: varCtx.variables,
  };
}

export function makeGraphQLQueryRequest({
  queryName,
  schema,
  input,
  client,
  enableSubscription = false,
  forceReactivity,
  autoIncludeIdField,
  onError,
}: {
  queryName: string;
  schema: IntrospectionQuery;
  input?: Record<string, any>;
  client: Client;
  enableSubscription?: boolean;
  forceReactivity?: boolean;
  autoIncludeIdField?: string;
  /**
   * Hears every error result the live result skips (it keeps its last data). The first result's
   * error also rejects the promise.
   */
  onError?: (error: CombinedError) => void;
}) {
  let currentData: any;
  // `subscribe` and the observable symbol, served by the proxy itself: assigned onto the data, they
  // went with it at the first update, which replaces `currentData`
  let ownMembers: Record<PropertyKey, unknown> = {};
  const dataProxy = once(
    () =>
      new Proxy(currentData, {
        get(_target, prop, receiver) {
          if (Object.hasOwn(ownMembers, prop)) return ownMembers[prop];
          svelteSubscriber();
          const val = Reflect.get(currentData, prop, receiver);
          if (typeof val === "function") {
            return val.bind(currentData);
          }
          return val;
        },
      }),
  );

  let svelteSubscriber: () => void = () => {};

  const { operationString, variables } = makeOperation({
    operationVerb: "query",
    queryName,
    input,
    schema,
    autoIncludeIdField,
  });

  // The promise's query. Shared, so an observable started while it is still on its way joins it
  // rather than asking a second time: without a cache exchange, the observable's own query would
  // go to the network too.
  let firstResultArrived = false;
  const firstQuery = pipe(
    client.query(operationString, variables) as Source<any>,
    share,
  );

  // Once the first result is in, a (re)started observable asks again: from the cache when a
  // subscription pushes the current state anyway, with the client's policy otherwise, its only way
  // to refresh.
  const laterQuery = () =>
    client.query(
      operationString,
      variables,
      enableSubscription ? { requestPolicy: "cache-first" } : undefined,
    ) as Source<any>;

  const observableSources: Source<any>[] = [
    lazy(() => (firstResultArrived ? laterQuery() : firstQuery)),
  ];
  if (enableSubscription) {
    const { operationString: subOpString, variables: subVars } = makeOperation({
      operationVerb: "subscription",
      queryName,
      input,
      schema,
      autoIncludeIdField,
    });
    observableSources.push(client.subscription(subOpString, subVars));
  }
  const observable = toObservable(
    pipe(
      merge(observableSources),
      dedupeResults(queryName),
      // A failed update keeps the last data. Thrown from here it would escape into whichever source
      // pushed it (a subscription transport, a network exchange) as an uncaught error, so it goes to
      // `onError` instead. The first result's error rejects the promise below.
      filter((v: any) => {
        if (!v.error) return true;
        onError?.(v.error);
        return false;
      }),
      shareLatest,
      map((v: any) => {
        const data = v.data?.[queryName];
        if (typeof data === "object" && data !== null) {
          currentData = data;
          return dataProxy();
        }
        return data;
      }),
    ),
  );
  const subscribeable = asSubscribeable(observable);

  const subscriberReady = svelteReactivityReady.then(() => {
    svelteSubscriber = createSubscriber((update) => {
      let seen = currentData;
      const unsub = observable.subscribe(() => {
        if (seen === currentData || isEqual(seen, currentData)) return;
        seen = currentData;
        setTimeout(update, 0);
      });
      return () => unsub.unsubscribe();
    });
  });

  const promise = new Promise<any>((resolve, reject) => {
    pipe(
      firstQuery,
      take(1),
      subscribe((v: any) => {
        firstResultArrived = true;
        if (v.error) {
          reject(v.error);
          return;
        }

        const data = v.data?.[queryName];
        if (typeof data !== "object" || data === null) {
          resolve(data);
          return;
        }
        if (typeof forceReactivity === "boolean" && forceReactivity) {
          subscriberReady.then(() => resolve(subscribeable));
          return;
        }

        currentData = data;
        observableSources.push(fromValue({ data: { [queryName]: data } }));

        subscriberReady.then(() => {
          try {
            ownMembers = subscribeable;
            resolve(dataProxy());
          } catch (err) {
            reject(err);
          }
        });
      }),
    );
  });

  Object.assign(promise, subscribeable);
  return promise;
}

export function makeGraphQLMutationRequest({
  mutationName,
  input,
  client,
  schema,
  autoIncludeIdField,
}: {
  mutationName: string;
  input: Record<string, any>;
  client: Client;
  schema: IntrospectionQuery;
  autoIncludeIdField?: string;
}) {
  const { operationString, variables } = makeOperation({
    operationVerb: "mutation",
    queryName: mutationName,
    input,
    schema,
    autoIncludeIdField,
  });

  const observable = toObservable(
    pipe(
      pipe(client.mutation(operationString, variables) as any, share),
      map((v: any) => {
        if (v.error) {
          throw v.error;
        }

        const data = v.data?.[mutationName];
        return data;
      }),
    ),
  );

  const promise = new Promise<any>((resolve, reject) => {
    pipe(
      client.mutation(operationString, variables) as any,
      take(1),
      subscribe((v: any) => {
        if (v.error) {
          reject(v.error);
          return;
        }

        resolve(v.data?.[mutationName]);
      }),
    );
  });

  Object.assign(promise, asSubscribeable(observable));
  return promise;
}

export function makeGraphQLSubscriptionRequest({
  subscriptionName,
  input,
  client,
  schema,
  autoIncludeIdField,
}: {
  subscriptionName: string;
  input: Record<string, any>;
  client: Client;
  schema: IntrospectionQuery;
  autoIncludeIdField?: string;
}) {
  const { operationString, variables } = makeOperation({
    operationVerb: "subscription",
    queryName: subscriptionName,
    input,
    schema,
    autoIncludeIdField,
  });

  return asSubscribeable(
    pipe(
      client.subscription(operationString, variables) as any,
      dedupeResults(subscriptionName),
      map((v: any) => {
        if (v.error) {
          throw v.error;
        }

        return v.data?.[subscriptionName];
      }),
      toObservable,
    ),
  ) as any;
}

function stringifySelection({
  parentTypeName,
  selection,
  types,
  autoIncludeIdField,
  varCtx,
}: {
  selection: Record<string, any>;
  parentTypeName: string;
  types: readonly IntrospectionType[];
  autoIncludeIdField?: string;
  varCtx: VarContext;
}) {
  const parentType = types.find((t) => t.name === parentTypeName);

  // Only where the type has the field (result objects without an identity
  // have none), all the way down, and without writing it into the caller's
  // selection object, which is often shared.
  const entries = Object.entries(selection);
  if (
    autoIncludeIdField &&
    typeof selection[autoIncludeIdField] === "undefined" &&
    parentType &&
    "fields" in parentType &&
    parentType.fields.some((f) => f.name === autoIncludeIdField)
  ) {
    entries.unshift([autoIncludeIdField, true]);
  }

  const ret = entries
    .filter(([key]) => key !== argsKey)
    // fallow-ignore-next-line complexity
    .reduce((acc, [key, value]) => {
      if (typeof value === "object") {
        const subField =
          parentType && "fields" in parentType
            ? parentType.fields.find((f) => f.name === key)
            : undefined;

        let argsString = "";
        if (value[argsKey] && subField) {
          argsString = serializeArguments({
            args: value[argsKey],
            types,
            fieldArgs: subField.args,
            varCtx,
          });
        }

        const subNamedType = subField
          ? unwrapNamedType(subField.type, types)
          : undefined;

        if (isCompositeKind(subNamedType?.kind)) {
          acc += `${key}${argsString} ${stringifySelection({
            parentTypeName: subNamedType!.name,
            selection: value,
            types,
            autoIncludeIdField,
            varCtx,
          })}
`;
        } else {
          acc += `${key}${argsString}
`;
        }
      } else {
        if (typeof value === "boolean" && value) {
          acc += `${key}
`;
        }
      }
      return acc;
    }, "");

  return `{
${ret} }`;
}

/**
 * The entries to send: `undefined` means "not given", so it is left out like a missing key. Only an
 * explicit `null` is sent as null, which resolvers may tell apart (clear a value vs. keep it).
 */
function givenEntries(obj: object): [string, any][] {
  return Object.entries(obj).filter(([, value]) => value !== undefined);
}

function serializeArguments({
  args,
  fieldArgs,
  types,
  varCtx,
}: {
  args: Record<any, any>;
  fieldArgs: readonly IntrospectionInputValue[];
  types: readonly IntrospectionType[];
  varCtx: VarContext;
}) {
  const entries = givenEntries(args);

  if (entries.length > 0) {
    return `(${entries
      .map(([key, value]) => {
        const gqlArg = fieldArgs.find((a) => a.name === key);

        if (!gqlArg) {
          throw new Error(
            `Argument ${key} not found in field args list ${JSON.stringify(fieldArgs.map((a) => a.name))}`,
          );
        }

        const varName = allocateVarName(varCtx, key);
        varCtx.declarations.push(`$${varName}: ${typeToString(gqlArg.type)}`);
        varCtx.variables[varName] = serializeArgValue({
          arg: value,
          gqlArg,
          types,
        });

        return `${key}: $${varName}`;
      })
      .join(", ")})`;
  }

  return "";
}

/** Strips a NON_NULL / LIST / NON_NULL wrapper chain down to the named type. */
function unwrapInputType(type: IntrospectionInputValue["type"]) {
  for (const wrapper of ["NON_NULL", "LIST", "NON_NULL"]) {
    if (type.kind === wrapper) {
      type = (type as any).ofType;
    }
  }
  return type;
}

function serializeDate(arg: Date, gqlArg: IntrospectionInputValue) {
  // list arguments serialize their items with the list's type
  const name = (unwrapInputType(gqlArg.type) as any).name;
  switch (name) {
    case "Date":
      return DateResolver.serialize(arg);
    case "DateTime":
      return DateTimeISOResolver.serialize(arg);
    default:
      throw new Error(
        `Unrecognized date type ${name}, expected Date or DateTime`,
      );
  }
}

function serializeInputObject({
  arg,
  gqlArg,
  types,
}: {
  arg: object;
  gqlArg: IntrospectionInputValue;
  types: readonly IntrospectionType[];
}) {
  const typeName = (unwrapInputType(gqlArg.type) as any).name;
  const referenceInputObject = types.find((t) => t.name === typeName);

  if (referenceInputObject?.kind !== "INPUT_OBJECT") {
    return arg;
  }

  const result: Record<string, any> = {};
  for (const [key, value] of givenEntries(arg)) {
    const subArgType = referenceInputObject.inputFields.find(
      (t) => t.name === key,
    );

    if (!subArgType) {
      throw new Error(
        `Expected an INPUT_OBJECT hit in named based lookup for name ${key} with arg ${referenceInputObject.inputFields.map((f) => f.name).join(", ")}`,
      );
    }

    result[key] = serializeArgValue({
      arg: value,
      types,
      gqlArg: subArgType,
    });
  }
  return result;
}

function serializeArgValue({
  arg,
  gqlArg,
  types,
}: {
  arg: any;
  gqlArg: IntrospectionInputValue;
  types: readonly IntrospectionType[];
}): any {
  if (arg === null) {
    return null;
  }

  if (Array.isArray(arg)) {
    return arg.map((v) => serializeArgValue({ arg: v, types, gqlArg }));
  }

  if (arg instanceof Date) {
    return serializeDate(arg, gqlArg);
  }

  if (typeof arg === "object") {
    return serializeInputObject({ arg, gqlArg, types });
  }

  return serializePrimitive(arg);
}

function serializePrimitive(arg: unknown) {
  // only list items get here undefined, and a list has no way to leave one out
  if (arg === undefined) {
    return null;
  }
  if (["string", "number", "bigint", "boolean"].includes(typeof arg)) {
    return arg;
  }
  if (typeof arg === "symbol" || typeof arg === "function") {
    throw new Error(`Cannot stringify a ${typeof arg} to send as gql arg`);
  }
  throw new Error("Cannot stringify an unknown type");
}
