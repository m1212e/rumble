// Serves the fetch handler on Node's http servers (and what builds on them,
// like Express): turns `req` into a web `Request` and writes the `Response`
// to `res`.

// The parts of Node's types we use, so users on other runtimes don't need
// @types/node.
type NodeRequest = {
  method?: string;
  url?: string;
  headers: Record<string, string | string[] | undefined>;
  socket: object;
  readableEnded: boolean;
  on(event: string, listener: (...args: any[]) => void): unknown;
  pause(): unknown;
  resume(): unknown;
};
type NodeResponse = {
  statusCode: number;
  headersSent: boolean;
  destroyed: boolean;
  writableFinished: boolean;
  setHeader(name: string, value: string): unknown;
  flushHeaders(): void;
  write(chunk: Uint8Array): boolean;
  end(chunk?: Uint8Array): unknown;
  destroy(): unknown;
  on(event: string, listener: () => void): unknown;
  once(event: string, listener: () => void): unknown;
};

/** What Express adds to a request. */
type ExpressExtras = { originalUrl?: string; body?: unknown };

/** The body as it arrives. Reading stops when nobody wants more of it. */
function streamBody(req: NodeRequest): ReadableStream<Uint8Array> {
  let open = true;
  const finish = (settle: () => void) => {
    if (open) settle();
    open = false;
  };
  return new ReadableStream<Uint8Array>({
    start(controller) {
      req.on("data", (chunk: Uint8Array) => {
        if (!open) return;
        controller.enqueue(new Uint8Array(chunk));
        if ((controller.desiredSize ?? 0) <= 0) req.pause();
      });
      req.on("end", () => finish(() => controller.close()));
      req.on("error", (err) => finish(() => controller.error(err)));
      req.on("close", () =>
        finish(() => controller.error(new Error("the request was aborted"))),
      );
    },
    pull() {
      req.resume();
    },
    cancel() {
      open = false;
      // the rest is thrown away, so the answer still reaches the client
      req.resume();
    },
  });
}

function bodyOf(req: NodeRequest & ExpressExtras) {
  if (req.method === "GET" || req.method === "HEAD") return undefined;
  // a body parser (e.g. `express.json()`) read the stream already
  if (req.readableEnded && req.body !== undefined)
    return typeof req.body === "string" || req.body instanceof Uint8Array
      ? (req.body as BodyInit)
      : JSON.stringify(req.body);
  return streamBody(req);
}

function toRequest(
  req: NodeRequest & ExpressExtras,
  signal: AbortSignal,
): Request {
  const headers = new Headers();
  for (const [name, value] of Object.entries(req.headers)) {
    // HTTP/2 pseudo headers are not headers to `fetch`
    if (value === undefined || name.startsWith(":")) continue;
    for (const v of [value].flat()) headers.append(name, v);
  }
  const protocol = "encrypted" in req.socket ? "https" : "http";
  const host = req.headers.host ?? req.headers[":authority"] ?? "localhost";
  // Express cuts the mount path off `url`
  const path = req.originalUrl ?? req.url ?? "/";
  const url = path.startsWith("/") ? `${protocol}://${host}${path}` : path;
  return new Request(url, {
    method: req.method,
    headers,
    body: bodyOf(req),
    signal,
    // needed to send a stream, but missing in the DOM types
    duplex: "half",
  } as RequestInit);
}

/** Resolves when `res` takes more data, or never will. */
const writable = (res: NodeResponse) =>
  new Promise<void>((resolve) => {
    res.once("drain", resolve);
    res.once("close", resolve);
  });

/** Sends each chunk when it is there, until the client goes away. */
async function sendStream(
  res: NodeResponse,
  body: ReadableStream<Uint8Array>,
): Promise<void> {
  const reader = body.getReader();
  const stop = () => void reader.cancel().catch(() => {});
  res.on("close", stop);
  if (res.destroyed) stop();
  res.flushHeaders();
  while (true) {
    const { value, done } = await reader.read();
    if (done) break;
    if (!res.write(value) && !res.destroyed) await writable(res);
  }
  res.end();
}

async function send(res: NodeResponse, response: Response): Promise<void> {
  res.statusCode = response.status;
  for (const [name, value] of response.headers) res.setHeader(name, value);
  const events = response.headers
    .get("content-type")
    ?.startsWith("text/event-stream");
  if (events && response.body) return sendStream(res, response.body);
  res.end(new Uint8Array(await response.arrayBuffer()));
}

export function toNodeHandler(handle: (request: Request) => Promise<Response>) {
  return async (req: NodeRequest, res: NodeResponse): Promise<void> => {
    const gone = new AbortController();
    res.on("close", () => {
      if (!res.writableFinished) gone.abort();
    });
    let request: Request;
    try {
      request = toRequest(req, gone.signal);
    } catch {
      // e.g. a malformed host header
      res.statusCode = 400;
      res.end();
      return;
    }
    try {
      await send(res, await handle(request));
    } catch (err) {
      if (gone.signal.aborted) return;
      // a rejection here would take the whole process down
      console.error("rumble: a request failed", err);
      if (res.headersSent) {
        res.destroy();
        return;
      }
      res.statusCode = 500;
      res.end();
    }
  };
}
