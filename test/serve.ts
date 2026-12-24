import { serve as srvx } from "srvx";

/**
 * Serves a fetch handler on a free port.
 */
export async function serve(handle: (request: Request) => Promise<Response>) {
  const server = srvx({
    port: 0,
    hostname: "localhost",
    silent: true,
    fetch: handle,
  });

  await server.ready();

  return {
    url: server.url!.replace(/\/$/, ""),
    stop: () => server.close(true),
  };
}
