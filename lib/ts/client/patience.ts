// How long the client waits for the API before it makes do with less.

const PATIENCE = 2000;
const PATIENCE_OFFLINE = 100;

/**
 * Whether the browser knows that it has no connection. It may lack one without
 * knowing.
 */
export const isOffline = () =>
  typeof navigator !== "undefined" && navigator.onLine === false;

/**
 * How long a live query may stay without an answer, in milliseconds. A WebSocket
 * says nothing while it has no connection, or lost it unnoticed.
 */
export const patience = () => (isOffline() ? PATIENCE_OFFLINE : PATIENCE);
