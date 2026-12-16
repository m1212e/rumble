import { describe, expect, test } from "bun:test";
import { join } from "node:path";
import type { Logger } from "drizzle-orm";
import { drizzle } from "drizzle-orm/bun-sqlite";
import { migrate } from "drizzle-orm/bun-sqlite/migrator";
import { rumble } from "../../lib";
import { relations } from "./db/relations";
import * as schema from "./db/schema";

/**
 * A live list query is a smart subscription: every published change runs the
 * list resolver again. Yoga's executor memoizes the arguments per field node
 * and variables, so each of those runs gets the very same `args` object. The
 * list and count resolvers used to write the guarded where back into it
 * (`args.where = guarded.where`), so every run guarded the already guarded
 * where again: the related tables' read rules and the column exposure
 * conditions were added once more per change, the statement grew with every
 * change and eventually overflowed drizzle's stack.
 */
describe("live list queries keep their arguments across changes", () => {
  const makeInstance = async () => {
    const statements: string[] = [];
    const logger: Logger = {
      logQuery: (sql) => {
        statements.push(sql);
      },
    };
    const db = drizzle(":memory:", { relations, logger });
    await migrate(db, {
      migrationsFolder: join(import.meta.dir, "..", "drizzle"),
    });

    const r = rumble({ db, schema, context: () => ({}) });
    // a relation filter is guarded with the related table's read rules, a
    // column filter with the rules exposing the column: both add to the where
    r.abilityBuilder.posts.allow("read").when({ where: { title: "visible" } });
    r.abilityBuilder.comments.allow("read").when({
      where: { published: true },
      columns: { id: true, postId: true, text: true },
    });
    r.object({ table: "users" });
    r.object({ table: "posts" });
    r.object({ table: "comments" });
    r.query({ table: "comments" });
    r.countQuery({ table: "comments" });
    const pubsub = r.pubsub({ table: "comments" });

    const envelop = r.createYoga().getEnveloped({} as never);
    return { statements, pubsub, envelop };
  };

  const statementsPerChange = async (document: string) => {
    const { statements, pubsub, envelop } = await makeInstance();
    const result = await envelop.subscribe({
      schema: envelop.schema,
      document: envelop.parse(document),
      variableValues: {
        where: {
          post: { title: { eq: "visible" } },
          someNumber: { gt: 1 },
        },
      },
      contextValue: await envelop.contextFactory(),
    });
    if (!(Symbol.asyncIterator in result)) {
      throw new Error(`expected a subscription: ${JSON.stringify(result)}`);
    }
    const updates = result[Symbol.asyncIterator]();

    const sent: string[] = [];
    for (let change = 0; change < 4; change++) {
      statements.length = 0;
      const update = await updates.next();
      expect(update.value?.errors).toBeUndefined();
      sent.push(statements.join("\n"));
      setTimeout(() => pubsub.created(), 0);
    }
    await updates.return?.();
    return sent;
  };

  test("the list query sends the same statement on every change", async () => {
    const sent = await statementsPerChange(/* GraphQL */ `
      subscription ($where: CommentsWhereInputArgument) {
        comments(where: $where) {
          id
        }
      }
    `);
    expect(sent[0]).toContain("posts_table");
    for (const statement of sent.slice(1)) expect(statement).toBe(sent[0]!);
  });

  test("the count query sends the same statement on every change", async () => {
    const sent = await statementsPerChange(/* GraphQL */ `
      subscription ($where: CommentsWhereInputArgument) {
        commentsCount(where: $where)
      }
    `);
    expect(sent[0]).toContain("posts_table");
    for (const statement of sent.slice(1)) expect(statement).toBe(sent[0]!);
  });
});
