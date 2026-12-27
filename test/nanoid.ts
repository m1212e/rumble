import { randomInt } from "node:crypto";

const nanoidLength = 30;

/**
 * No lookalike characters or accidental words.
 * https://github.com/CyberAP/nanoid-dictionary?tab=readme-ov-file#nolookalikessafe
 */
const alphabet = "6789BCDGHJKLMNPQRTWbcdghjkmnpqrtwz";

/**
 * A random id, as the engine makes them.
 */
export function nanoid(): string {
  return Array.from(
    { length: nanoidLength },
    () => alphabet[randomInt(alphabet.length)],
  ).join("");
}
