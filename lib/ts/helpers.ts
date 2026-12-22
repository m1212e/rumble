import { customAlphabet } from "nanoid";

const nanoidLength = 30;

/**
 * A random id without lookalike characters or accidental words.
 * https://github.com/CyberAP/nanoid-dictionary?tab=readme-ov-file#nolookalikessafe
 */
export const nanoid = customAlphabet(
  "6789BCDGHJKLMNPQRTWbcdghjkmnpqrtwz",
  nanoidLength,
);

/** Like es-toolkit's `delay`, without keeping the process alive. */
export function sleep(ms: number) {
  return new Promise<void>((resolve) => {
    // longer than setTimeout's limit would fire at once
    const timer: any = setTimeout(resolve, Math.min(ms, 2 ** 31 - 1));
    timer?.unref?.();
  });
}

/** POSTs `body` as JSON; throws unless the answer is a 2xx. */
export async function postJson(url: string, body: unknown) {
  const res = await fetch(url, {
    method: "POST",
    body: JSON.stringify(body),
    headers: { "content-type": "application/json" },
  });

  await res.body?.cancel();

  if (!res.ok) {
    throw new Error(
      `Failed to send data to ${url}: ${res.status} ${res.statusText}`,
    );
  }
}
