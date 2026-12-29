// An entry of its own (`@m1212e/rumble/error`): it must not load the engine, so
// it imports only types.
import type { ErrorCode } from "#wasm";

/**
 * Throw it to send its message to the client. Other errors reach clients
 * only as "Unexpected error.".
 *
 * Code that also runs where there is no API, like a job, can import it from
 * `@m1212e/rumble/error`, which doesn't start the engine.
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
