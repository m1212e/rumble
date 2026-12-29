import { type DocumentNode, print } from "graphql";
import { rumble } from "../../lib/ts";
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
    // tests look at the statements sent
    missingIndexWarnings: false,
  });

  const UserRef = r.implementObject({
    refName: "User",
    table: "users",
    fields: (t) => ({
      fullName: t.field({
        type: "String",
        nullable: true,
        resolve: ({ parent: user }) => `${user.firstName} ${user.lastName}`,
      }),
      firstName: t.field({
        type: "String",
        nullable: true,
        resolve: ({ parent: user }) => user.firstName,
      }),
    }),
  });

  r.implementQuery({ table: "users" });
  // tests add app level filters, next to which a count needs `isAllowed`
  r.implementCount({ table: "users", isAllowed: () => true });

  r.implementObject({ refName: "Post", table: "posts" });
  r.implementQuery({ table: "posts" });

  r.implementObject({ refName: "Comment", table: "comments" });
  r.implementQuery({ table: "comments" });

  r.mutationField("updateUsername", {
    type: UserRef,
    args: { userId: "String", firstName: "String" },
    resolve: async ({ args, guarded }) => {
      const [user] = await guarded.users.update({
        where: (u) => u.id.eq(args.userId),
        set: { firstName: args.firstName },
      });

      if (!user) {
        throw new Error("User not found");
      }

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
