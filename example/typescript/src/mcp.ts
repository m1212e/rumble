import { rumble } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { db } from "./db/db";

/*

  An MCP server, so AI agents can use your api. They get a tool for every query, and the same abilities
  apply. Start this and add http://localhost:3000/mcp to your agent.

*/

const r = await rumble({
  db,
  context: (request, { mcp }) => ({
    userId: 2,
    // whether the request came in via MCP
    viaMcp: mcp ?? false,
    isBot: request.headers.get("x-bot") === "1",
  }),
  mcp: {
    path: "/mcp",
    instructions: "A small blog with users and their posts.",
    // offers all mutations. By default only those marked with `mcp: true` are available
    // mutations: true,

    // OPTIONAL: Let agents sign in with OAuth. Check the token in your `context` function
    // oauth: {
    //   resource: "https://api.example.com/mcp",
    //   authorizationServers: ["https://auth.example.com"],
    // },
  },
  // callers via MCP always count as AI. Here you can tell rumble about others, e.g. bots which use GraphQL
  isAI: (context) => context.isBot,
  // keep a log of what the agents do
  onMcpCall: (call, context) =>
    console.info(`User ${context.userId} called ${call.tool}: ${call.outcome}`),
});

r.abilities.users.allow("read");
r.abilities.posts.allow("read");

/*

  You can hide data from AI, no matter what the other abilities allow. Without arguments, `hideFromAI()`
  hides the whole table.

*/

r.abilities.users.hideFromAI(["email"]);

/*

  Conditions, filters and resolvers know about it as well.

*/

r.abilities.posts.allow("update").when(({ context, isAI }) => ({
  // agents may only change drafts
  where: { authorId: context.userId, ...(isAI && { published: false }) },
}));

const Post = r.implementObject({ table: "posts" });
r.implementObject({ table: "users" });
r.implementQuery({ table: "posts" });
r.implementQuery({ table: "users" });

r.mutationField("renamePost", {
  type: Post,
  description: "Gives a post another title",
  // offers this mutation to agents
  mcp: true,
  args: { id: "Int", title: "String" },
  resolve: ({ args, guarded }) =>
    guarded.posts.updateOne({
      where: { id: args.id },
      set: { title: args.title },
    }),
});

serve({ port: 3000, fetch: r.handle, websocket: r.websocketHooks });
console.info("The MCP server runs at http://localhost:3000/mcp");
