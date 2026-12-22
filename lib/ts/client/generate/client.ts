export const autoGenerationPreamble = `// This file is auto-generated. Do not edit manually.
// @generated
/* eslint-disable */
// biome-ignore-all lint: This file is auto-generated
// biome-ignore-all assist: This file is auto-generated
// biome-ignore-all syntax: This file is auto-generated`;

export function generateClient({
  apiUrl,
  rumbleImportPath,
  useExternalUrqlClient,
  schemaPath,
  forceReactivity,
  autoIncludeId,
}: {
  rumbleImportPath: string;
  useExternalUrqlClient: string | boolean;
  apiUrl?: string;
  schemaPath: string;
  forceReactivity?: boolean;
  autoIncludeId?: string | boolean;
}) {
  const imports: string[] = [];
  let code: string = "";

  const idInclude =
    typeof autoIncludeId === "string"
      ? `\n    autoIncludeIdField: '${autoIncludeId}'`
      : autoIncludeId === true
        ? `\n    autoIncludeIdField: 'id'`
        : "";

  if (typeof useExternalUrqlClient === "string") {
    imports.push(`import { urqlClient } from "${useExternalUrqlClient}";`);
  }

  imports.push(`import { Client, fetchExchange } from '@urql/core';`);
  imports.push(`import { cacheExchange } from '@urql/exchange-graphcache';`);
  imports.push(`import { nativeDateExchange } from '${rumbleImportPath}';`);
  imports.push(`import { schema } from '${schemaPath}';`);

  imports.push(
    `import { makeMutation, makeSubscription, makeQuery } from '${rumbleImportPath}';`,
  );

  const forceReactivityFieldString =
    typeof forceReactivity === "boolean" && forceReactivity
      ? `\n    forceReactivity: true`
      : "";

  const idField =
    typeof autoIncludeId === "string"
      ? autoIncludeId
      : autoIncludeId === true
        ? "id"
        : undefined;

  // the field the client adds to every selection, so the result types carry it too
  const idTypeString = idField ? `, '${idField}'` : "";
  const queryTypeArgs = `, ${typeof forceReactivity === "boolean" && forceReactivity}${idTypeString}`;

  code += `
export const defaultOptions: ConstructorParameters<Client>[0] = {
  url: "${apiUrl ?? "PLEASE PROVIDE A URL WHEN GENERATING OR IMPORT AN EXTERNAL URQL CLIENT"}",
  fetchSubscriptions: true,
  exchanges: [cacheExchange({ schema }), nativeDateExchange, fetchExchange],
  fetchOptions: {
    credentials: "include",
  },
  requestPolicy: "cache-and-network",
}
`;

  if (!useExternalUrqlClient) {
    code += `
const urqlClient = new Client(defaultOptions);
`;
  }

  code += `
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
  mutate: makeMutation<Mutation${idTypeString}>({
	  urqlClient,
		schema,${idInclude}
  }),
  /**
   * Subscribes to updates. Each query has a twin here that sends its result
   * again whenever it changes. Await it for the first result, subscribe to it
   * for the rest.
   *
   * @example
   * \`\`\`ts
   * const users = await client.subscribe.users({ id: true, name: true });
   * users.subscribe((u) => console.log(u));
   * \`\`\`
   */
  subscribe: makeSubscription<Subscription${queryTypeArgs}>({
	  urqlClient,
		schema,${forceReactivityFieldString}${idInclude}
  }),
  /**
   * Fetches data. Pick the fields you need.
   *
   * @example
   * \`\`\`ts
   * const users = await client.query.users({ id: true, name: true });
   * \`\`\`
   */
  query: makeQuery<Query${queryTypeArgs}>({
	  urqlClient,
		schema,${forceReactivityFieldString}${idInclude}
  }),
}`;

  return {
    imports,
    code,
  };
}
