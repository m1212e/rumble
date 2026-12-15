import { type DocumentNode, parse, print } from "graphql";
import { rumble } from "../../src";
import type { DB } from "../db/db";

export async function makeRumbleSeedInstance(
  db: DB,
  userId?: string,
  defaultLimit: number | null = null,
) {
  const r = await rumble({
    db,
    context: () => ({ userId: userId ?? "123" }),
    defaultLimit,
  });

  const UserRef = r.object({
    refName: "User",
    table: "users",
    fields: {
      fullName: {
        type: "String",
        resolve: (user) => `${user.firstName} ${user.lastName}`,
      },
      firstName: {
        type: "String",
        resolve: (user) => user.firstName,
      },
    },
  });
  r.query({ table: "users" });
  r.countQuery({ table: "users" });

  r.object({ refName: "Post", table: "posts" });
  r.query({ table: "posts" });

  r.object({ refName: "Comment", table: "comments" });
  r.query({ table: "comments" });

  r.mutationField("updateUsername", {
    type: UserRef,
    args: { userId: "String!", firstName: "String!" },
    resolve: async (_root, args, _ctx, { db }) => {
      const [user] = await db.users.update({
        where: (u) => u.id.eq(args.userId),
        set: { firstName: args.firstName },
      });
      if (!user) throw new Error("User not found");
      return user;
    },
  });

  return {
    rumble: r,
    build: () => {
      const context = { userId: userId ?? "123" };
      const executor = ({
        document,
        variables,
      }: {
        document: DocumentNode;
        variables?: Record<string, unknown>;
      }) => r.execute({ query: print(document), variables }, context);
      return { executor };
    },
  };
}
