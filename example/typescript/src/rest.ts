import { rumble } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { Webhook } from "standardwebhooks";
import { db } from "./db/db";

/*

  A REST api next to GraphQL, made from the same queries and mutations and with the same abilities.
  Start this and visit http://localhost:3000/api for the docs.

*/

const r = await rumble({
  db,
  // the docs. By default they are only available in development
  apiDocs: true,
  context: () => ({ userId: 2 }),
  rest: {
    basePath: "/api",
    // related rows only contain their id by default. With 1 you get them in full, but not the ones related to them
    relationDepth: 1,
    webhooks: {
      // only for this example, since our target is on localhost. Without this, only public https urls
      // are possible. Do not use it in production, callers could reach your internal network with it
      allowAnyTarget: true,

      // ask a target first if it wants the messages
      // verifyTargets: true,

      // how many can run at the same time
      // maxActive: 1000,

      // Send the messages yourself. The url comes from the caller, so if your server can reach
      // an internal network, it is safest to use a proxy which only allows public addresses
      // send: (url, body, headers) => fetch(proxied(url), { method: "POST", body, headers }),
    },
  },
});

r.abilities.posts.allow(["read", "delete"]);
const Post = r.implementObject({ table: "posts" });

/*

  GET /api/posts?limit=2
  GET /api/post/1
  QUERY /api/posts with the arguments as a JSON body, for when they get too long for a url

*/

r.implementQuery({ table: "posts" });

/*

  Mutations use POST, unless their name starts with another method. This one is

  DELETE /api/deletePost/1

*/

r.mutationField("deletePost", {
  type: Post,
  args: { id: "ID" },
  resolve: ({ args, guarded }) =>
    guarded.posts.deleteOne({ where: { id: Number(args.id) } }),
});

/*

  Webhooks: rumble can send the results of a subscription to a url. Name the subscription you want:

  POST /api/webhook
  { "subscription": "posts", "variables": { "limit": 10 }, "url": "http://localhost:3000/target" }

  The answer contains an `id` and a `secret`. Use DELETE /api/webhook/{id} to stop it.

  This is what the receiving side looks like. All messages are signed, so check them with a library
  of https://www.standardwebhooks.com

*/

const secret = process.env.WEBHOOK_SECRET;

async function receive(request: Request) {
  const body = await request.text();
  if (secret) {
    new Webhook(secret).verify(body, Object.fromEntries(request.headers));
  }

  // { kind: "subscription", action: "next", id, payload: { data } } for each result,
  // and at the end one with the action "complete", with `errors` if something went wrong.
  // Answer with 404 or 410 if you do not want any more
  console.info(JSON.parse(body));

  // Answer with a 2xx status within 30 seconds, otherwise the message is sent again a few times.
  // A message might arrive twice, it has the same `webhook-id` header then
  return new Response(null, { status: 204 });
}

serve({
  port: 3000,
  fetch: (request) =>
    new URL(request.url).pathname === "/target"
      ? receive(request)
      : r.handle(request),
  websocket: r.websocketHooks,
});
console.info("Visit http://localhost:3000/api");

/*

  A webhook subscription lives in the instance which started it. End them properly when your
  server stops, so the targets know they have to subscribe again.

*/

process.on("SIGTERM", async () => {
  await r.close();
  process.exit(0);
});
