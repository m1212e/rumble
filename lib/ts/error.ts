/**
 * Tells clients what kind of error a `RumbleError` is. GraphQL sends it as
 * `extensions.code`; REST and MCP answer with the matching HTTP status.
 */
export type RumbleErrorCode =
  | "BAD_REQUEST" // 400
  | "UNAUTHENTICATED" // 401
  | "FORBIDDEN" // 403
  | "NOT_FOUND"; // 404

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
  readonly code?: RumbleErrorCode;

  constructor(message: string, options?: { code?: RumbleErrorCode }) {
    super(message);
    this.name = "RumbleError";
    this.code = options?.code;
  }
}
