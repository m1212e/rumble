use std::fmt;

/// An error rumble reports to clients. Internal errors (the database, a
/// host resolver failing unexpectedly) are masked as "Unexpected error." in
/// production, see [`ErrorConfig`](crate::graphql::ErrorConfig).
#[derive(Debug, Clone)]
pub struct Error {
    message: String,
    internal: bool,
    code: Option<&'static str>,
    trace_id: Option<String>,
}

impl Error {
    /// An error meant for the client, e.g. a denied ability or invalid input.
    pub fn new(msg: impl Into<String>) -> Self {
        Self { message: msg.into(), internal: false, code: None, trace_id: None }
    }

    /// The caller may not do this (`FORBIDDEN`, HTTP 403 over REST).
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(msg).with_code("FORBIDDEN")
    }

    /// The thing asked for does not exist, or the caller may not see it
    /// (`NOT_FOUND`, HTTP 404 over REST).
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(msg).with_code("NOT_FOUND")
    }

    /// The caller is not signed in, or its credentials are invalid
    /// (`UNAUTHENTICATED`, HTTP 401 over REST and MCP).
    pub fn unauthenticated(msg: impl Into<String>) -> Self {
        Self::new(msg).with_code("UNAUTHENTICATED")
    }

    /// The request itself is wrong (`BAD_REQUEST`, HTTP 400).
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(msg).with_code("BAD_REQUEST")
    }

    /// The code of this name, if rumble knows it (codes map to HTTP
    /// statuses, so only these are kept).
    pub fn known_code(code: &str) -> Option<&'static str> {
        ["FORBIDDEN", "NOT_FOUND", "UNAUTHENTICATED", "BAD_REQUEST"].into_iter().find(|c| *c == code)
    }

    /// The HTTP status of a code (REST, MCP and context failures).
    pub fn status_of_code(code: Option<&str>) -> Option<u16> {
        match code? {
            "BAD_REQUEST" => Some(400),
            "UNAUTHENTICATED" => Some(401),
            "FORBIDDEN" => Some(403),
            "NOT_FOUND" => Some(404),
            "INTERNAL_SERVER_ERROR" => Some(500),
            _ => None,
        }
    }

    /// The status answering a request whose context could not be built:
    /// the code's, else 500 for internal errors and 401 for the rest (a
    /// context that refuses a caller on purpose).
    pub fn context_status(&self) -> u16 {
        Self::status_of_code(self.code).unwrap_or(if self.internal { 500 } else { 401 })
    }

    /// Sets `extensions.code` of the GraphQL error.
    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = Some(code);
        self
    }

    pub fn code(&self) -> Option<&'static str> {
        self.code
    }

    /// An error the client should not see the details of.
    pub fn internal(msg: impl Into<String>) -> Self {
        Self { message: msg.into(), internal: true, code: None, trace_id: None }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn is_internal(&self) -> bool {
        self.internal
    }

    /// The trace of the operation that failed (OpenTelemetry trace id), as
    /// reported errors carry it when telemetry is on.
    pub fn trace_id(&self) -> Option<&str> {
        self.trace_id.as_deref()
    }

    pub(crate) fn with_trace_id(mut self, trace_id: Option<String>) -> Self {
        self.trace_id = trace_id;
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<toasty_core::Error> for Error {
    fn from(e: toasty_core::Error) -> Self {
        Self::internal(e.to_string())
    }
}

impl From<async_graphql::Error> for Error {
    fn from(e: async_graphql::Error) -> Self {
        Self::new(e.message)
    }
}
