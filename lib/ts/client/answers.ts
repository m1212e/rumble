// Reads what JSON has another form for in the answer of a request.

/**
 * Turns a value of the answer into what the client hands out.
 */
export type Read = (value: any) => any;

/**
 * Applies `read` to the items of a list, however deep, or to a single value.
 */
export function eachItem(read: Read): Read {
  const each: Read = (value) =>
    Array.isArray(value) ? value.map(each) : value && read(value);

  return each;
}

const toDate: Read = (value) => new Date(value);

/**
 * How to read the scalars that JSON has another form for. The API sends a
 * `BigInt` as text when a number would be rounded.
 */
export const READERS: Record<string, Read> = {
  Date: toDate,
  DateTime: toDate,
  BigInt: (value) => (typeof value === "string" ? BigInt(value) : value),
};

/**
 * Reads some fields of a row, or of the rows of a list.
 */
export function readFields(readers: [string, Read][]): Read | undefined {
  if (readers.length === 0) {
    return undefined;
  }

  return eachItem((row) => {
    // a copy: the row may belong to urql's cache
    const copy = { ...row };
    for (const [key, read] of readers) {
      copy[key] = read(copy[key]);
    }

    return copy;
  });
}
