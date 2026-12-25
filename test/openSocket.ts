import type { rumble } from "../lib/ts";

type Hooks = Awaited<ReturnType<typeof rumble>>["websocketHooks"];

/**
 * Opens an in-memory connection through the crossws hooks.
 */
export function openSocket(
  r: { websocketHooks: Hooks },
  peer: Parameters<Hooks["open"]>[0],
) {
  r.websocketHooks.open(peer);

  return {
    message: (data: string) =>
      r.websocketHooks.message(peer, { text: () => data }),
    close: () => r.websocketHooks.close(peer),
  };
}
