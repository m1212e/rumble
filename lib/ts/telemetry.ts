// Loads OpenTelemetry, which is optional.

import { RumbleError } from "./error";

/**
 * Loads `@opentelemetry/api`, which only apps that trace have installed. Its
 * name is no literal, which bundlers would look up in every app.
 */
export async function openTelemetry() {
  const name = "@opentelemetry/api";

  try {
    return await import(/* @vite-ignore */ /* webpackIgnore: true */ name);
  } catch (error) {
    throw new RumbleError(
      `rumble: \`otel\` needs the package ${name}: install it, or pass the module as \`otel.api\` if you bundle your app (${error})`,
    );
  }
}
