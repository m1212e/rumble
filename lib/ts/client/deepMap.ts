import { isPlainObject } from "es-toolkit";

/**
 * Applies `fn` to every leaf of nested arrays and plain objects. Arrays are
 * copied, plain objects changed in place; other objects (like `Date`) are
 * leaves. Circular references are left as they are.
 */
export function mapValuesDeep(input: any, fn: (value: any) => any) {
  const seen = new WeakSet();

  const recurse = (value: any): any => {
    if (Array.isArray(value)) {
      return value.map(recurse);
    }

    if (isPlainObject(value)) {
      if (seen.has(value)) {
        return value;
      }

      seen.add(value);

      for (const key of Object.keys(value)) {
        value[key] = recurse(value[key]);
      }

      return value;
    }

    return fn(value);
  };

  return recurse(input);
}
