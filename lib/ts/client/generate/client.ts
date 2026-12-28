export const autoGenerationPreamble = `// This file is auto-generated. Do not edit manually.
// @generated
/* eslint-disable */
// biome-ignore-all lint: This file is auto-generated
// biome-ignore-all assist: This file is auto-generated
// biome-ignore-all syntax: This file is auto-generated`;

/**
 * The code of the client itself, after the types.
 */
export function generateClient({
  apiUrl,
  rumbleImportPath,
  useExternalUrqlClient,
  schemaPath,
  forceReactivity = false,
  autoIncludeId,
  keys = {},
}: {
  rumbleImportPath: string;
  useExternalUrqlClient: string | boolean;
  apiUrl?: string;
  schemaPath: string;
  forceReactivity?: boolean;
  autoIncludeId?: string | boolean;

  /**
   * Code of the functions that give the cache the key of a type's objects,
   * for types without an `id`.
   */
  keys?: Record<string, string>;
}) {
  const idField = autoIncludeId === true ? "id" : autoIncludeId || undefined;

  const imports = [
    // a table may well be called `clients`, whose type is `Client`
    `import { Client as UrqlClient, fetchExchange } from '@urql/core';`,
    `import { cacheExchange } from '@urql/exchange-graphcache';`,
    `import { schema } from '${schemaPath}';`,
    `import { makeMutation, makeSubscription, makeQuery, rumbleExchange } from '${rumbleImportPath}';`,
  ];

  if (typeof useExternalUrqlClient === "string") {
    imports.unshift(`import { urqlClient } from "${useExternalUrqlClient}";`);
  }

  const options = (reactive: boolean) =>
    [
      "urqlClient",
      "schema",
      reactive && "forceReactivity: true",
      idField && `autoIncludeIdField: '${idField}'`,
    ]
      .filter(Boolean)
      .map((option) => `    ${option},`)
      .join("\n");

  // the field the client adds to every selection, so the result types carry it too
  const idType = idField ? `, '${idField}'` : "";
  const queryTypes = `, ${forceReactivity}${idType}`;

  const cacheKeys = Object.entries(keys)
    .map(([type, key]) => `        ${type}: ${key},\n`)
    .join("");

  const code = `
export const defaultOptions: ConstructorParameters<typeof UrqlClient>[0] = {
  url: "${apiUrl ?? "PLEASE PROVIDE A URL WHEN GENERATING OR IMPORT AN EXTERNAL URQL CLIENT"}",
  fetchSubscriptions: true,
  exchanges: [
    cacheExchange({
      schema,
      keys: {
${cacheKeys}      },
    }),
    rumbleExchange,
    fetchExchange,
  ],
  fetchOptions: {
    credentials: "include",
  },
  requestPolicy: "cache-and-network",
};
${useExternalUrqlClient ? "" : "\nconst urqlClient = new UrqlClient(defaultOptions);\n"}
export const client = {
  /**
   * Runs a mutation. Pass its arguments under \`__args\` and pick the fields
   * to return.
   *
   * @example
   * \`\`\`ts
   * await client.mutate.updateUser({ __args: { id, name }, id: true });
   * \`\`\`
   */
  mutate: makeMutation<Mutation${idType}>({
${options(false)}
  }),

  /**
   * Subscribes to updates. The queries of a table have a twin here that sends
   * its result again whenever it changes. Await it for the first result,
   * subscribe to it for the rest.
   *
   * @example
   * \`\`\`ts
   * const users = await client.subscribe.users({ id: true, name: true });
   * users.subscribe((u) => console.log(u));
   * \`\`\`
   */
  subscribe: makeSubscription<Subscription${queryTypes}>({
${options(forceReactivity)}
  }),

  /**
   * Fetches data. Pick the fields you need.
   *
   * @example
   * \`\`\`ts
   * const users = await client.query.users({ id: true, name: true });
   * \`\`\`
   */
  query: makeQuery<Query${queryTypes}>({
${options(forceReactivity)}
  }),
};
`;

  return { imports, code };
}
