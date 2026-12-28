import { buildSchema, graphqlSync } from "graphql";

/**
 * Answers `query` with `data` once more, by graphql-js and the SDL. The result
 * equals `{ data }` if every value fits the type the SDL gives its field, and
 * has graphql-js' errors if not. Fields can't be renamed in `query`.
 */
export function answeredByGraphqlJs(sdl: string, query: string, data: unknown) {
  const result = graphqlSync({
    schema: buildSchema(sdl, { assumeValid: true }),
    source: query,
    rootValue: data,
  });

  return JSON.parse(JSON.stringify(result));
}
