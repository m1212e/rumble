/**
 * Adds a query field to `r` and returns a function that calls its callback
 * with the `guarded` of that field's resolver. What the callback throws comes
 * back as it was thrown.
 */
export function insideResolver(r: any) {
  let body: (guarded: any) => Promise<void>;

  r.queryField("insideResolver", {
    type: "Boolean",
    resolve: async ({ guarded }: any) => {
      await body(guarded);
      return true;
    },
  });

  return async <T>(callback: (guarded: any) => Promise<T>): Promise<T> => {
    let outcome: { value: T } | { error: unknown } | undefined;

    body = async (guarded) => {
      try {
        outcome = { value: await callback(guarded) };
      } catch (error) {
        outcome = { error };
      }
    };

    const { errors } = await r.execute({ query: "{ insideResolver }" }, {});
    if (!outcome || errors) {
      throw new Error(`the resolver did not run: ${JSON.stringify(errors)}`);
    }

    if ("error" in outcome) {
      throw outcome.error;
    }

    return outcome.value;
  };
}
