import type { ErrorCode } from "#wasm";

/**
 * Throw it to send its message to the client. Other errors reach clients
 * only as "Unexpected error.".
 *
 * @example
 * ```ts
 * throw new RumbleError("Admins only.", { code: "FORBIDDEN" });
 * ```
 */
export class RumbleError extends Error {
  readonly code?: ErrorCode;

  constructor(message: string, options?: { code?: ErrorCode }) {
    super(message);
    this.name = "RumbleError";
    this.code = options?.code;
  }
}
