import { client, createClient } from "./generated-client/client";

/*

  How to use the generated client. Start main.ts with `bun run dev` first, it generates the client
  and runs the api. Then run this file with `bun src/client.ts`.

*/

/*

  Select the fields you want, everything is typed. Arguments go into `__args`.

*/

const posts = await client.query.posts({
  __args: { where: { published: { eq: true } }, orderBy: { title: "asc" } },
  id: true,
  title: true,
  author: { id: true, name: true },
});

console.info(posts);

/*

  Dates are `Date` objects. A decimal is a string, so no digit gets lost.

  A subscription is used in the same way. Awaiting it gives you the current data, and `subscribe`
  tells you whenever it changes. If the connection is lost, the client reconnects by itself.

*/

const users = await client.subscribe.users({ id: true, name: true });
console.info(users[0]?.name);

const stop = users.subscribe((data) =>
  console.info(
    "The users are now",
    data?.map((user) => user.name),
  ),
);

await client.mutate.updateUsername({
  __args: { userId: 2, newName: "Jane Smith" },
  id: true,
  name: true,
});

await new Promise((resolve) => setTimeout(resolve, 1000));
stop();

/*

  A client belongs to one user, since it caches what the api answered. After a login or logout without
  a page load, call `reset()`. It empties the cache and runs open queries and subscriptions again.

*/

client.reset();

/*

  If you render pages on a server, create a client for each request and pass on the cookies.

*/

export function clientFor(request: Request) {
  return createClient({
    fetchOptions: {
      headers: { cookie: request.headers.get("cookie") ?? "" },
    },
  });
}

/*

  You can also bring your own urql client, e.g. to use other exchanges. Pass its path to `clientCreator`
  with `useExternalUrqlClient: "../urqlClient"` and export it there as `urqlClient`. Place the `rumbleExchange`
  right below the cache, so queries and subscriptions share their results:

  import { rumbleExchange } from "@m1212e/rumble/client";

  export const urqlClient = new Client({
    url: "http://localhost:3000/graphql",
    exchanges: [
      cacheExchange({ schema }),
      rumbleExchange,
      fetchExchange,
    ],
    fetchSubscriptions: true,
  });

  With your own urql client there is no `reset()`. Create a new one after a login or logout.

  On a server, the exported `client` would share this urql client between all of your visitors, and they
  could see each others data. There, call `createClient(new Client(...))` for each request. Or export a
  `ResettableClient`, which does so by itself wherever there is no page:

  import { ResettableClient } from "@m1212e/rumble/client";

  export const urqlClient = new ResettableClient(options, { isForBrowser: true });

*/

process.exit(0);
