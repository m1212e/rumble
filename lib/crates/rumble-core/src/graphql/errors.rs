//! Errors as GraphQL has them.

use async_graphql::{ErrorExtensionValues, ErrorExtensions, ServerError, Value as Gql};

use crate::error::INTERNAL_SERVER_ERROR;
use crate::{Error, ErrorCode};

/// Marks internal errors so [`crate::Engine::execute`] can mask them.
pub(crate) const INTERNAL: &str = "rumbleInternal";

/// The `code` among the extensions of an error.
pub(crate) fn code_of(extensions: Option<&ErrorExtensionValues>) -> Option<&str> {
    match extensions?.get("code")? {
        Gql::String(code) => Some(code),
        _ => None,
    }
}

/// The error of a read whose row does not exist, or not for the caller.
pub(super) fn is_not_found(e: &async_graphql::Error) -> bool {
    code_of(e.extensions.as_ref()) == Some(ErrorCode::NotFound.name())
}

pub(crate) fn gql_err(e: Error) -> async_graphql::Error {
    let mut err = async_graphql::Error::new(e.message().to_string());
    if e.is_internal() {
        err = err.extend_with(|_, ext| {
            ext.set(INTERNAL, true);
            ext.set("code", INTERNAL_SERVER_ERROR);
        });
    }

    if let Some(code) = e.code() {
        err = err.extend_with(|_, ext| ext.set("code", code.name()));
    }

    if !e.columns().is_empty() {
        let columns: Vec<Gql> = e.columns().iter().map(Gql::from).collect();
        err = err.extend_with(|_, ext| ext.set("columns", columns));
    }

    err
}

/// The error as one of a whole response, which no field caused.
pub(crate) fn server_error(e: Error) -> ServerError {
    let mut error = gql_err(e).into_server_error(Default::default());
    error.locations.clear();
    error
}
