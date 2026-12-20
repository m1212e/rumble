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
   * A mutation that can be used to e.g. create, update or delete data.
   */
  mutate: makeMutation<Mutation${idTypeString}>({
	  urqlClient,
		schema,${idInclude}
  }),
  /**
   * Subscriptions. Every query has a subscription twin of the same name: it sends the current
   * result first and again whenever it changes. Await it for the first result, subscribe to it
   * (or read it in a Svelte effect) for the updates.
   */
  subscribe: makeSubscription<Subscription${queryTypeArgs}>({
	  urqlClient,
		schema,${forceReactivityFieldString}${idInclude}
  }),
  /**
   * A one-time fetch of data.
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
