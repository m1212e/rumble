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

  /**
   * The columns it is about, which clients get as well. A write through
   * `guarded` that breaks a constraint of the database names them.
   */
  readonly columns?: string[];

  /**
   * `cause` stays on the server.
   */
  constructor(
    message: string,
    options?: { code?: ErrorCode; columns?: string[]; cause?: unknown },
  ) {
    super(message, options);
    this.name = "RumbleError";
    this.code = options?.code;
    this.columns = options?.columns;
  }
}
