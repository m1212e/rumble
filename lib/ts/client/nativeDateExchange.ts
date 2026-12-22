import type { Exchange } from "@urql/core";
import { map, pipe } from "wonka";
import { mapValuesDeep } from "./deepMap";

const dateIsoRegex =
  /^\d{4}-\d{2}-\d{2}(?:[Tt ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2})?)?$/;

/**
 * An urql exchange that turns ISO date strings in results into `Date`s. The
 * generated client adds it.
 */
export const nativeDateExchange: Exchange = ({ client: _client, forward }) => {
  return (operations$) => {
    const operationResult$ = forward(operations$);

    return pipe(
      operationResult$ as any,
      map((r: any) => {
        r.data = mapValuesDeep(r.data, (value) => {
          if (typeof value !== "string" || !dateIsoRegex.test(value)) {
            return value;
          }

          const date = Date.parse(value);
          if (!Number.isNaN(date)) {
            return new Date(date);
          }

          return value;
        });

        return r;
      }),
    ) as any;
  };
};
