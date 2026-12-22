// Reads request bodies up to the engine's size limit, so a huge upload is
// cut off while it streams instead of after it filled memory.

/** The body as text, or `undefined` once it grows past `max` bytes. */
export async function readBody(
  request: Request,
  max: number | undefined,
): Promise<string | undefined> {
  if (max === undefined) {
    return request.text();
  }
  const declared = Number(request.headers.get("content-length") ?? 0);
  if (declared > max) {
    return undefined;
  }
  if (!request.body) {
    return "";
  }
  const chunks: Uint8Array[] = [];
  let size = 0;
  for await (const chunk of request.body as unknown as AsyncIterable<Uint8Array>) {
    size += chunk.byteLength;
    if (size > max) {
      return undefined;
    }
    chunks.push(chunk);
  }
  const all = new Uint8Array(size);
  let at = 0;
  for (const c of chunks) {
    all.set(c, at);
    at += c.byteLength;
  }
  return new TextDecoder().decode(all);
}

export function tooLarge(max: number): Response {
  return Response.json(
    { errors: [{ message: `the request body is larger than ${max} bytes` }] },
    { status: 413, headers: { "x-content-type-options": "nosniff" } },
  );
}
