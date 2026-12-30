// The tools for guarded reads and writes, as resolvers get them.

import type { SQL } from "drizzle-orm";
import type { PgTransactionConfig } from "drizzle-orm/pg-core";
import type { Filter } from "#wasm";
import type {
  AliasOf,
  InsertOf,
  RowOf,
  TableKeys,
  UpdateOf,
  Where,
} from "./schema";

export type RequestTools<DB, Action extends string> = {
  /**
   * Your tables, guarded by the caller's abilities. Use it for every read and
   * write it can express, and your own Drizzle instance for the rest.
   *
   * The abilities are not asked again for each call. If your resolver changes what they
   * depend on, `guarded` goes by the old ones until it is done.
   *
   * @example
   * ```ts
   * await guarded.users.findMany({ where: { id: 1 } });
   * ```
   */
  guarded: { [T in TableKeys<DB>]: GuardedTable<DB, T, Action> };

  /**
   * Runs `fn` in one transaction. A throw rolls it back. `tx` is Drizzle's
   * transaction, for your own queries: it checks no abilities. Await a guarded
   * write before you start the next statement, else a refused write can take
   * that one back with it.
   *
   * `config` is that of Drizzle's `db.transaction`, e.g. for another isolation
   * level. Only the outer transaction takes one, not those inside of it.
   *
   * @example
   * ```ts
   * await transaction(async ({ guarded, tx }) => {
   *   await guarded.users.update({ where: { id: 1 }, set: { name: "Ada" } });
   *   await tx.insert(auditLog).values({ userId: 1 });
   * });
   *
   * await transaction(async ({ guarded }) => { ... }, {
   *   isolationLevel: "serializable",
   * });
   * ```
   */
  transaction<R>(
    fn: (
      tools: RequestTools<DB, Action> & {
        tx: DB extends { transaction(fn: (tx: infer Tx) => any): any }
          ? Tx
          : never;
      },
    ) => Promise<R>,
    config?: PgTransactionConfig,
  ): Promise<R>;
};

export type GuardedTable<DB, T extends string, Action extends string> = {
  /**
   * Reads the matching rows the caller may read, up to `defaultLimit` (100)
   * unless you pass a `limit`. It may be higher, but not than that of a rule.
   *
   * @example
   * ```ts
   * await guarded.posts.findMany({
   *   where: { published: true },
   *   orderBy: { createdAt: "desc", id: "asc" },
   *   limit: 20,
   * });
   * ```
   */
  findMany(
    options?: Matching<DB, T, Action> &
      Sorted<DB, T> & { limit?: number; offset?: number },
  ): Promise<RowOf<DB, T>[]>;

  /**
   * Reads the first matching row the caller may read.
   */
  findFirst(
    options?: Matching<DB, T, Action> & Sorted<DB, T>,
  ): Promise<RowOf<DB, T> | undefined>;

  /**
   * Like `findFirst`, but throws a `NOT_FOUND` error when the caller can't read
   * a matching row.
   */
  findFirstOrThrow(
    options?: Matching<DB, T, Action> & Sorted<DB, T>,
  ): Promise<RowOf<DB, T>>;

  /**
   * Counts the matching rows the rules let the caller read, no more than
   * `limit`. Rows that an app level filter drops count as well.
   */
  count(
    options?: Matching<DB, T, Action> & { limit?: number; offset?: number },
  ): Promise<number>;

  /**
   * Inserts a row the caller may create and returns it.
   *
   * @example
   * ```ts
   * await guarded.users.insert({ name: "Ada" });
   * ```
   */
  insert(
    row: InsertOf<DB, T>,
    options?: { action?: Action },
  ): Promise<RowOf<DB, T> | undefined>;

  /**
   * Inserts rows the caller may create and returns them.
   */
  insert(
    rows: readonly InsertOf<DB, T>[],
    options?: { action?: Action },
  ): Promise<RowOf<DB, T>[]>;

  /**
   * Updates the matching rows the caller may update and returns them, or only
   * how many there were with `returning: false`. That doesn't load the rows, so
   * use it for thousands of them. With app level filters, columns the caller
   * may set on some rows only, or rules that read the updated table again it
   * has to load them nevertheless.
   *
   * What allows the update has to hold before and after it. If it changes a row
   * so that no ability matches any more, it is rolled back with a `FORBIDDEN`
   * error, and the log says which condition failed.
   *
   * @example
   * ```ts
   * const count = await guarded.notifications.update({
   *   where: { read: false },
   *   set: { read: true },
   *   returning: false,
   * });
   * ```
   */
  update(
    options: Writing<DB, T, Action> & {
      set: UpdateOf<DB, T>;
      returning: false;
    },
  ): Promise<number>;
  update(
    options: Writing<DB, T, Action> & { set: UpdateOf<DB, T> },
  ): Promise<RowOf<DB, T>[]>;

  /**
   * Updates the one matching row and returns it. Changes nothing and throws a
   * `NOT_FOUND` error when no row the caller may update matches, or a
   * `BAD_REQUEST` error when several do.
   *
   * @example
   * ```ts
   * const user = await guarded.users.updateOne({
   *   where: { id: 1 },
   *   set: { name: "Ada" },
   * });
   * ```
   */
  updateOne(
    options: Writing<DB, T, Action> & { set: UpdateOf<DB, T> },
  ): Promise<RowOf<DB, T>>;

  /**
   * Like `update`, but throws a `NOT_FOUND` error when no row the caller may
   * update matches.
   *
   * @example
   * ```ts
   * const hidden = await guarded.posts.updateOrThrow({
   *   where: { authorId: 1 },
   *   set: { published: false },
   * });
   * ```
   */
  updateOrThrow(
    options: Writing<DB, T, Action> & { set: UpdateOf<DB, T> },
  ): Promise<[RowOf<DB, T>, ...RowOf<DB, T>[]]>;

  /**
   * Deletes the matching rows the caller may delete and returns them, or only
   * how many there were with `returning: false`. That doesn't load the rows
   * unless the table has an app level filter.
   */
  delete(
    options: Writing<DB, T, Action> & { returning: false },
  ): Promise<number>;
  delete(options: Writing<DB, T, Action>): Promise<RowOf<DB, T>[]>;

  /**
   * Deletes the one matching row and returns it as it was. Deletes nothing and
   * throws a `NOT_FOUND` error when no row the caller may delete matches, or a
   * `BAD_REQUEST` error when several do.
   */
  deleteOne(options: Writing<DB, T, Action>): Promise<RowOf<DB, T>>;

  /**
   * Like `delete`, but throws a `NOT_FOUND` error when no row the caller may
   * delete matches.
   */
  deleteOrThrow(
    options: Writing<DB, T, Action>,
  ): Promise<[RowOf<DB, T>, ...RowOf<DB, T>[]]>;

  /**
   * Returns the caller's ability as a filter for `where`.
   */
  filter(action: Action): Promise<Filter>;

  /**
   * Returns the caller's ability as a condition for your own Drizzle queries.
   * It limits rows only, not columns.
   *
   * @example
   * ```ts
   * const canRead = await guarded.users.sql("read");
   * await db.select().from(users).where(canRead());
   *
   * // under another name
   * const authors = alias(users, "authors");
   * await db.select().from(authors).where(canRead(authors));
   * ```
   */
  sql(action: Action): Promise<(table?: AliasOf<DB, T>) => SQL>;
};

/**
 * `action` is the ability to check instead of the usual one.
 */
type Writing<DB, T extends string, Action> = {
  /**
   * The rows to change. A part that says nothing (`{}`, `and(undefined)`,
   * `isNull: false`) is an error, as it would match more rows than meant.
   * `Filter.always()` stands for every row the caller may change, `EmptyFilter`
   * leaves a part out.
   */
  where: Where<DB, T>;
  action?: Action;
};

type Sorted<DB, T extends string> = {
  /**
   * The columns to sort by, first one first.
   */
  orderBy?: { [Column in keyof RowOf<DB, T>]?: "asc" | "desc" };
};

type Matching<DB, T extends string, Action> = Partial<Writing<DB, T, Action>>;
