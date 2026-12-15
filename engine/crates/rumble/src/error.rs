use std::fmt;

/// An error rumble reports to clients. Internal errors (the database, a
/// host resolver failing unexpectedly) are masked as "Unexpected error." in
/// production, see [`ErrorConfig`](crate::graphql::ErrorConfig).
#[derive(Debug, Clone)]
pub struct Error {
    message: String,
    internal: bool,
    code: Option<&'static str>,
}

impl Error {
    /// An error meant for the client, e.g. a denied ability or invalid input.
    pub fn new(msg: impl Into<String>) -> Self {
        Self { message: msg.into(), internal: false, code: None }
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
        Self { message: msg.into(), internal: true, code: None }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn is_internal(&self) -> bool {
        self.internal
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
