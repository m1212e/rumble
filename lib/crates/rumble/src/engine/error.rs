//! The error rumble reports to clients.

use std::fmt;
use std::sync::Arc;

use async_graphql::PathSegment;

/// Tells clients what kind of error it is. GraphQL sends it as
/// `extensions.code`; REST and MCP answer with the matching HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "typescript", derive(serde::Serialize, tsify::Tsify), serde(rename_all = "SCREAMING_SNAKE_CASE"))]
pub enum ErrorCode {
    /// The request itself is wrong (400).
    BadRequest,

    /// The caller is not signed in, or its credentials are invalid (401).
    Unauthenticated,

    /// The caller may not do this (403).
    Forbidden,

    /// The thing asked for does not exist, or the caller may not see it (404).
    NotFound,

    /// It doesn't go with what is there already, like a second account with the
    /// same name (409).
    Conflict,

    /// It took too long (504).
    Timeout,
}

/// The code clients see on internal errors.
pub(crate) const INTERNAL_SERVER_ERROR: &str = "INTERNAL_SERVER_ERROR";

impl ErrorCode {
    /// The code as clients see it, e.g. `NOT_FOUND`.
    pub fn name(self) -> &'static str {
        match self {
            Self::BadRequest => "BAD_REQUEST",
            Self::Unauthenticated => "UNAUTHENTICATED",
            Self::Forbidden => "FORBIDDEN",
            Self::NotFound => "NOT_FOUND",
            Self::Conflict => "CONFLICT",
            Self::Timeout => "TIMEOUT",
        }
    }

    /// The code of this name.
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::BadRequest, Self::Unauthenticated, Self::Forbidden, Self::NotFound, Self::Conflict, Self::Timeout]
            .into_iter()
            .find(|code| code.name() == name)
    }

    /// The HTTP status of REST, MCP and context failures.
    pub fn status(self) -> u16 {
        match self {
            Self::BadRequest => 400,
            Self::Unauthenticated => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::Conflict => 409,
            Self::Timeout => 504,
        }
    }
}

/// An error rumble reports to clients. Internal errors (the database, a
/// host resolver failing unexpectedly) are masked as "Unexpected error." in
/// production, see [`ErrorConfig`](crate::engine::graphql::ErrorConfig).
#[derive(Debug, Clone)]
pub struct Error {
    message: String,
    internal: bool,
    code: Option<ErrorCode>,

    /// See [`Error::schema_changed`].
    schema_changed: bool,

    /// The columns it is about.
    columns: Vec<String>,

    /// What the database said, or the host's code threw. Clients never see it.
    cause: Option<Arc<dyn std::error::Error + Send + Sync>>,

    /// The field of the answer that failed, see [`Error::path`].
    path: Option<String>,
}

/// An error of Postgres, by the fields it sends. The driver's own error type is
/// the host's, so the host reads it.
#[derive(Debug, Clone, Default)]
pub struct DatabaseError {
    /// The SQLSTATE, e.g. `23505`.
    pub code: String,

    pub table: Option<String>,
    pub constraint: Option<String>,
    pub column: Option<String>,
}

/// Finds an error of Postgres in what a driver failed with.
pub type ReadDatabaseError = fn(&(dyn std::error::Error + 'static)) -> Option<DatabaseError>;

/// Sees internal errors, which clients don't.
pub type ErrorReport = Arc<dyn Fn(&Error) + Send + Sync>;

impl Error {
    /// An error meant for the client, e.g. a denied ability or invalid input.
    pub fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            internal: false,
            code: None,
            schema_changed: false,
            columns: vec![],
            cause: None,
            path: None,
        }
    }

    /// What a subscription reads changed, so that only a new one can go on
    /// ([`SCHEMA_CHANGED`](crate::engine::SCHEMA_CHANGED)).
    #[cfg(feature = "runtime-schema")]
    pub(crate) fn schema_changed() -> Self {
        Self { schema_changed: true, ..Self::new("The tables this request reads changed; send it again.") }
    }

    pub(crate) fn is_schema_changed(&self) -> bool {
        self.schema_changed
    }

    /// The caller may not do this (`FORBIDDEN`, HTTP 403 over REST).
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(msg).with_code(ErrorCode::Forbidden)
    }

    /// The thing asked for does not exist, or the caller may not see it
    /// (`NOT_FOUND`, HTTP 404 over REST).
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(msg).with_code(ErrorCode::NotFound)
    }

    /// No row of `model` that the caller may `action` matches.
    pub fn no_row(model: &str, action: &str) -> Self {
        Self::not_found(format!("No matching `{model}` row to {action}."))
    }

    /// The caller is not signed in, or its credentials are invalid
    /// (`UNAUTHENTICATED`, HTTP 401 over REST and MCP).
    pub fn unauthenticated(msg: impl Into<String>) -> Self {
        Self::new(msg).with_code(ErrorCode::Unauthenticated)
    }

    /// The request itself is wrong (`BAD_REQUEST`, HTTP 400).
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(msg).with_code(ErrorCode::BadRequest)
    }

    /// The status answering a request whose context could not be built:
    /// the code's, else 500 for internal errors and 401 for the rest (a
    /// context that refuses a caller on purpose).
    pub fn context_status(&self) -> u16 {
        self.code.map_or(if self.internal { 500 } else { 401 }, ErrorCode::status)
    }

    /// Sets `extensions.code` of the GraphQL error.
    pub fn with_code(mut self, code: ErrorCode) -> Self {
        self.code = Some(code);
        self
    }

    /// Names the columns it is about, as `extensions.columns` of the GraphQL error.
    pub fn with_columns(mut self, columns: Vec<String>) -> Self {
        self.columns = columns;
        self
    }

    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Keeps what it comes from, for [`source`](std::error::Error::source).
    pub fn with_cause(mut self, cause: impl std::error::Error + Send + Sync + 'static) -> Self {
        self.cause = Some(Arc::new(cause));
        self
    }

    /// The field of the answer that failed, e.g. `users.posts`, for the reports
    /// of internal errors.
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    pub(crate) fn at(mut self, path: &[PathSegment]) -> Self {
        let fields = path.iter().filter_map(|segment| match segment {
            PathSegment::Field(name) => Some(name.as_str()),
            PathSegment::Index(_) => None,
        });

        self.path = (!path.is_empty()).then(|| fields.collect::<Vec<_>>().join("."));
        self
    }

    /// Takes over what the database said from `e`.
    pub(crate) fn caused_by(mut self, e: Error) -> Self {
        self.cause = e.cause;
        self
    }

    /// The error of Postgres it comes from.
    pub(crate) fn database(&self, read: ReadDatabaseError) -> Option<DatabaseError> {
        let mut cause: Option<&(dyn std::error::Error + 'static)> = self.cause.as_deref().map(|e| e as _);
        while let Some(e) = cause {
            if let Some(found) = read(e) {
                return Some(found);
            }

            cause = e.source();
        }

        None
    }

    pub fn code(&self) -> Option<ErrorCode> {
        self.code
    }

    /// An error the client should not see the details of.
    pub fn internal(msg: impl Into<String>) -> Self {
        Self { internal: true, ..Self::new(msg) }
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

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause.as_deref().map(|e| e as _)
    }
}

impl From<toasty_core::Error> for Error {
    fn from(e: toasty_core::Error) -> Self {
        Self::internal(e.to_string()).with_cause(e)
    }
}

impl From<async_graphql::Error> for Error {
    fn from(e: async_graphql::Error) -> Self {
        Self::new(e.message)
    }
}
