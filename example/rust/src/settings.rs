//! Options you might want to look at before you go live. All of them are
//! optional, the defaults are meant to be safe.

use std::time::Duration;

use rumble::{Cors, Error, Limits, TelemetryConfig};

/// What a request may ask for. These are the defaults, `None` turns one off.
/// `Limits::development()` has none on queries.
pub fn limits() -> Limits {
    Limits {
        // how deeply a query may be nested. If your clients get errors about this, increase it
        max_depth: Some(6),
        max_complexity: Some(5000),
        max_aliases: Some(15),
        // how many rows a whole query may ask for. Three lists inside of each other are too
        // much if you do not give them a `limit`
        max_rows: Some(100_000),
        max_response_bytes: Some(32 * 1024 * 1024),
        max_body_bytes: Some(1024 * 1024),
        // queries which take longer are cancelled
        query_timeout: Some(Duration::from_secs(30)),
        // how long a write waits for another transaction
        write_wait: Some(Duration::from_secs(10)),
        ..Limits::default()
    }
}

/// Needed if a browser on another origin uses your api. This also applies to
/// WebSockets.
pub fn cors() -> Cors {
    Cors::origins(["https://app.example.org"]).credentials()
}

/// rumble writes `tracing` spans, which you can send to OpenTelemetry with the
/// `tracing-opentelemetry` crate. The variables of a request are left out, as they
/// may contain personal data. `redact` attaches them after you removed that.
pub fn telemetry() -> TelemetryConfig {
    TelemetryConfig::default().redact(|mut variables| {
        variables.as_object_mut()?.remove("password");
        Some(variables)
    })
}

/// Clients do not see the message of unexpected errors. This is where you get
/// them, e.g. to send them to your error tracker.
pub fn report(error: &Error) {
    eprintln!("Unexpected error at {}: {error}", error.path().unwrap_or("the start"));
}
