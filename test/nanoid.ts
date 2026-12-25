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
