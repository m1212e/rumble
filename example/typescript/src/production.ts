import { type RumbleLogger, rumble } from "@m1212e/rumble";
import { serve } from "crossws/server";
import { db } from "./db/db";

/*

  The options you might want to look at before you go live. All of them are optional, the defaults
  are meant to be safe.

  With NODE_ENV=development, `apiDocs` and `exposeErrors` are on and the limits on queries are off.

*/

// any logger with these functions works, like the one of pino
const logger: RumbleLogger = {
  info: (details, message) => console.info(message, details),
  warn: (details, message) => console.warn(message, details),
  error: (details, message) => console.error(message, details),
};

const r = await rumble({
  db,

  // GraphiQL, introspection and the REST docs. Fine to turn on for a public api
  apiDocs: false,

  // the most rows a list returns, no matter what the client asks for. Abilities can set their own `limit`
  defaultLimit: 100,

  // these are the defaults. Use `null` to turn one off. In development, the log tells you which of your
  // queries are beyond them
  limits: {
    // how deeply a query may be nested. If your clients get errors about this, increase it
    maxDepth: 6,
    maxComplexity: 5000,
    maxAliases: 15,
    // how many rows a whole query may ask for. Three lists inside of each other are too much
    // if you do not give them a `limit`. If you raise `defaultLimit`, you may have to raise this as well
    maxRows: 100_000,
    maxResponseBytes: 32 * 1024 * 1024,
    maxBodyBytes: 1024 * 1024,
    // queries which take longer are cancelled
    queryTimeoutMs: 30_000,
    // how long a write waits for another transaction
    writeWaitMs: 10_000,
    // there are a few more, let intellisense guide you
  },

  // Needed if a browser on another origin uses your api. This also applies to WebSockets
  cors: {
    origins: ["https://app.example.org"],
    credentials: true,
  },

  // turn this off if a proxy in front of your server already does it
  compression: true,

  // Clients do not see the message of unexpected errors. This is where you get them,
  // e.g. to send them to your error tracker
  onError: (message, { path, traceId, error }) =>
    console.error({ message, path, traceId, error }),

  // writes a line for every operation. The variables are left out, as they may contain personal data.
  // Set `includeVariables` to `true` or to a function which redacts them
  logger: { logger },

  // traces with OpenTelemetry. Needs the @opentelemetry/api package, and uses your global tracer unless you pass one
  // otel: { tracer: trace.getTracer("my-api") },

  // rumble warns on startup if an index for a relation is missing
  missingIndexWarnings: true,
});

r.abilities.posts.allow("read");
r.implementObject({ table: "posts" });
r.implementQuery({ table: "posts" });

// builds the api now instead of on the first request, so mistakes show up at the start
r.build();

const server = serve({
  port: 3000,
  fetch: r.handle,
  websocket: r.websocketHooks,
});

process.on("SIGTERM", async () => {
  await server.close();
  await r.close();
  await db.$client.end();
});

/*

  A few more things to keep in mind:

  - Run your server under something that restarts it (docker, systemd, kubernetes). If the engine of
    rumble ever crashes, the process exits.
  - rumble does not limit how many requests or connections a client may open. Do that in your proxy.
  - Use a connection pool with at least two connections.
  - Equal and similar reads which arrive at the same moment are sent to the database together.
    `sharedReads: false` turns this off.
  - If your abilities or filters go through many relations and are slow, try turning off the JIT
    of postgres: `new Pool({ options: "-c jit=off" })`

*/
