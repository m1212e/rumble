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
    `import { ${useExternalUrqlClient ? "ExportedClient, " : ""}makeMutation, makeSubscription, makeQuery, ResettableClient, rumbleExchange } from '${rumbleImportPath}';`,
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

const clientOn = (urqlClient: UrqlClient | ResettableClient${useExternalUrqlClient ? " | ExportedClient" : ""}) => ({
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
});
${useExternalUrqlClient ? EXTERNAL_CLIENT : OWN_CLIENT}`;

  return { imports, code };
}

/**
 * The exported clients, when the app brings the urql client.
 */
const EXTERNAL_CLIENT = `
/**
 * Makes a client on an urql client of yours. A server needs one per request,
 * as an urql client shares its cache and its running requests with everyone who
 * uses it.
 */
export const createClient = (urqlClient: UrqlClient | ResettableClient) =>
  clientOn(urqlClient);

/**
 * The client of the page. Where there is none, as on a server, use
 * \`createClient\`: this one is the same for all requests.
 */
export const client = clientOn(new ExportedClient(urqlClient));
`;

/**
 * The exported clients, with urql clients of their own.
 */
const OWN_CLIENT = `
const resettable = (urqlClient: ResettableClient) => ({
  ...clientOn(urqlClient),

  /**
   * Forgets everything the API answered so far. Call it when the user changes,
   * after a login or logout: open queries and subscriptions ask again with the
   * new cookies, and answers still on their way to the old user are dropped.
   */
  reset: () => urqlClient.reset(),
});

/**
 * Makes a client with a cache of its own. A server that renders pages makes one
 * per request. The options go over \`defaultOptions\`.
 *
 * @example
 * \`\`\`ts
 * const client = createClient({
 *   fetchOptions: { headers: { cookie: request.headers.get("cookie") ?? "" } },
 * });
 * \`\`\`
 */
export const createClient = (options: Partial<typeof defaultOptions> = {}) =>
  resettable(new ResettableClient({ ...defaultOptions, ...options }));

/**
 * The client of the page. Where there is none, as on a server, its requests
 * share nothing, not even a cache: use \`createClient\` there.
 */
export const client = resettable(
  new ResettableClient(defaultOptions, { isForBrowser: true }),
);
`;
