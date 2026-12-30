//! What the host's resolvers return: JSON, in which a field of an object may
//! still be missing until a client asks for it.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value as Json;

use crate::engine::{BoxFuture, Error};

/// Gives a value of [`Resolved::Later`].
pub type Later = Arc<dyn Fn() -> BoxFuture<Result<Resolved, Error>> + Send + Sync>;

/// The result of a resolver. The variants besides `Json` are only needed around
/// a value that comes later.
#[derive(Clone)]
pub enum Resolved {
    Json(Json),
    List(Vec<Resolved>),
    Object(HashMap<String, Resolved>),

    /// The value of an object's field, called for each time it is requested.
    Later(Later),
}

impl From<Json> for Resolved {
    fn from(value: Json) -> Self {
        Self::Json(value)
    }
}

impl Resolved {
    /// The field `name` of an object; null for what has none.
    pub(crate) fn field(&self, name: &str) -> Self {
        let value = match self {
            Self::Json(object) => object.get(name).cloned().map(Self::Json),
            Self::Object(fields) => fields.get(name).cloned(),
            Self::List(_) | Self::Later(_) => None,
        };

        value.unwrap_or(Self::Json(Json::Null))
    }

    /// The value itself, also when it comes later.
    pub(crate) async fn loaded(self) -> Result<Self, Error> {
        match self {
            Self::Later(load) => load().await,
            value => Ok(value),
        }
    }

    pub(crate) fn is_null(&self) -> bool {
        matches!(self, Self::Json(Json::Null))
    }

    /// The items of a list; `None` for anything else.
    pub(crate) fn into_items(self) -> Option<Vec<Self>> {
        match self {
            Self::Json(Json::Array(items)) => Some(items.into_iter().map(Self::Json).collect()),
            Self::List(items) => Some(items),
            _ => None,
        }
    }

    /// For types without fields of their own, where nothing comes later.
    pub(crate) fn into_json(self) -> Result<Json, Error> {
        match self {
            Self::Json(value) => Ok(value),
            _ => Err(Error::internal("expected a plain value")),
        }
    }
}
