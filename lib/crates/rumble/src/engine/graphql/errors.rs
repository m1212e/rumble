//! Errors as GraphQL has them.

use std::sync::Arc;

use async_graphql::{ErrorExtensionValues, ErrorExtensions, ServerError, Value as Gql};

use crate::engine::error::INTERNAL_SERVER_ERROR;
use crate::engine::{Error, ErrorCode, SCHEMA_CHANGED};

/// Marks internal errors so [`crate::engine::Engine::execute`] can mask them.
const INTERNAL: &str = "rumbleInternal";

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

    if e.is_schema_changed() {
        err = err.extend_with(|_, ext| ext.set("code", SCHEMA_CHANGED));
    }

    if !e.columns().is_empty() {
        let columns: Vec<Gql> = e.columns().iter().map(Gql::from).collect();
        err = err.extend_with(|_, ext| ext.set("columns", columns));
    }

    // for the reports, see [`take_internal`]
    err.source = Some(Arc::new(e));
    err
}

/// The error to report when `error` is an internal one: ours, which it has as
/// its source, or one async-graphql found in a value of the host.
pub(crate) fn take_internal(error: &mut ServerError) -> Option<Error> {
    let source = error.source.as_ref().and_then(|source| source.downcast_ref::<Error>()).cloned();
    let is_foreign = source.is_none() && error.message.starts_with("internal: ");
    let extensions = error.extensions.get_or_insert_default();
    let is_marked = extensions.get(INTERNAL).is_some();
    extensions.unset(INTERNAL);

    let has_code = extensions.get("code").is_some();
    if !is_marked && (!is_foreign || has_code) {
        return None;
    }

    if !has_code {
        extensions.set("code", INTERNAL_SERVER_ERROR);
    }

    Some(source.unwrap_or_else(|| Error::internal(&*error.message)).at(&error.path))
}

/// The error as one of a whole response, which no field caused.
pub(crate) fn server_error(e: Error) -> ServerError {
    let mut error = gql_err(e).into_server_error(Default::default());
    error.locations.clear();
    error
}
