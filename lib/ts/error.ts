/**
 * What went wrong, for clients: GraphQL puts it in `extensions.code`, and
 * REST and MCP answer with its HTTP status.
 */
export type RumbleErrorCode =
  | "BAD_REQUEST" // 400
  | "UNAUTHENTICATED" // 401
  | "FORBIDDEN" // 403
  | "NOT_FOUND"; // 404

/**
 * An error meant for the client: its message is shown even in production,
 * where other errors read "Unexpected error.". Thrown from `context`, it
 * answers 401 unless it has another code.
 */
export class RumbleError extends Error {
  readonly code?: RumbleErrorCode;

  constructor(message: string, options?: { code?: RumbleErrorCode }) {
    super(message);
    this.name = "RumbleError";
    this.code = options?.code;
  }
}
