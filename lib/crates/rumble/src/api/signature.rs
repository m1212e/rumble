//! Rust types as GraphQL types, for typed custom fields.
//!
//! Resolver arguments implement [`Args`] and return values [`OutputType`],
//! so a field's GraphQL signature comes from its resolver:
//!
//! ```ignore
//! #[derive(rumble::Args)]
//! struct Greet { name: String, times: Option<i32> }
//!
//! /// A greeting.
//! #[derive(rumble::Output)]
//! struct Greeting { text: String, loud: bool }
//!
//! // greet(name: String!, times: Int): Greeting!
//! b.query_field("greet").resolve(|r: rumble::Resolve<Me, Greet>| async move {
//!     Ok(Greeting { text: format!("hi {}", r.args.name), loud: false })
//! });
//! ```
//!
//! `String`, `bool`, `i32` (`Int`), `i64` (`BigInt`), `f64` (`Float`),
//! [`Id`] (`ID`), `serde_json::Value` (`JSON`), `Option<T>` (nullable) and
//! `Vec<T>` (lists) are built in; `#[derive(rumble::Input)]` makes input
//! objects, `#[derive(rumble::Enum)]` enums and `#[derive(rumble::Scalar)]`
//! scalars, as [`EmailAddress`](crate::EmailAddress) is one. Without arguments use `()`; for hand-written signatures
//! (`.arg(...)`, `.returns(...)`) use [`Raw`].

use crate::engine::types::{TypedName, Types};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{Error, Json};

/// A type custom fields can return.
pub trait OutputType {
    /// The GraphQL type, e.g. `String!`.
    fn type_ref() -> String;

    /// Adds the object types it needs.
    fn register(_types: &mut Types) {}

    fn into_json(self) -> Result<Json, Error>;
}

/// A type arguments can have.
pub trait InputType: Sized {
    fn type_ref() -> String;

    /// Adds the input types it needs.
    fn register(_types: &mut Types) {}

    fn from_json(value: Json) -> Result<Self, Error>;
}

/// A custom field's arguments.
pub trait Args: Sized {
    fn args() -> Vec<TypedName>;

    fn register(_types: &mut Types) {}
    fn from_args(value: Json) -> Result<Self, Error>;
}

/// A GraphQL `ID`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Id(pub String);

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for Id {
    fn from(s: String) -> Self {
        Id(s)
    }
}

impl From<&str> for Id {
    fn from(s: &str) -> Self {
        Id(s.into())
    }
}

/// Untyped arguments or results: the JSON as is, with the signature given by
/// `.arg(...)` and `.returns(...)`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Raw(pub Json);

impl Raw {
    /// Reads the arguments into any `Deserialize` type.
    pub fn parse<T: DeserializeOwned>(self) -> Result<T, Error> {
        serde_json::from_value(self.0).map_err(|e| Error::new(format!("invalid arguments: {e}")))
    }
}

impl Args for Raw {
    fn args() -> Vec<TypedName> {
        vec![]
    }

    fn from_args(value: Json) -> Result<Self, Error> {
        Ok(Raw(value))
    }
}

impl OutputType for Raw {
    fn type_ref() -> String {
        "JSON!".into()
    }

    fn into_json(self) -> Result<Json, Error> {
        Ok(self.0)
    }
}

impl Args for () {
    fn args() -> Vec<TypedName> {
        vec![]
    }

    fn from_args(_: Json) -> Result<Self, Error> {
        Ok(())
    }
}

/// Writes a scalar's value with Serde.
pub fn to_json(value: impl Serialize) -> Result<Json, Error> {
    serde_json::to_value(value).map_err(|e| Error::internal(e.to_string()))
}

/// Reads a scalar's value with Serde.
pub fn from_json<T: DeserializeOwned>(value: Json) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|e| Error::new(e.to_string()))
}

macro_rules! scalar {
    ($($ty:ty => $name:literal),* $(,)?) => {$(
        impl OutputType for $ty {
            fn type_ref() -> String {
                concat!($name, "!").into()
            }
            fn into_json(self) -> Result<Json, Error> {
                to_json(self)
            }
        }
        impl InputType for $ty {
            fn type_ref() -> String {
                concat!($name, "!").into()
            }
            fn from_json(value: Json) -> Result<Self, Error> {
                from_json(value)
            }
        }
    )*};
}

scalar! {
    String => "String",
    bool => "Boolean",
    i32 => "Int",
    i64 => "BigInt",
    f64 => "Float",
    Id => "ID",
    Json => "JSON",
}

impl<T: OutputType> OutputType for Option<T> {
    fn type_ref() -> String {
        T::type_ref().trim_end_matches('!').to_string()
    }

    fn register(types: &mut Types) {
        T::register(types)
    }

    fn into_json(self) -> Result<Json, Error> {
        self.map_or(Ok(Json::Null), T::into_json)
    }
}

impl<T: InputType> InputType for Option<T> {
    fn type_ref() -> String {
        T::type_ref().trim_end_matches('!').to_string()
    }

    fn register(types: &mut Types) {
        T::register(types)
    }

    fn from_json(value: Json) -> Result<Self, Error> {
        if value.is_null() { Ok(None) } else { T::from_json(value).map(Some) }
    }
}

impl<T: OutputType> OutputType for Vec<T> {
    fn type_ref() -> String {
        format!("[{}]!", T::type_ref())
    }

    fn register(types: &mut Types) {
        T::register(types)
    }

    fn into_json(self) -> Result<Json, Error> {
        self.into_iter().map(T::into_json).collect::<Result<_, _>>().map(Json::Array)
    }
}

impl<T: InputType> InputType for Vec<T> {
    fn type_ref() -> String {
        format!("[{}]!", T::type_ref())
    }

    fn register(types: &mut Types) {
        T::register(types)
    }

    fn from_json(value: Json) -> Result<Self, Error> {
        match value {
            Json::Array(items) => items.into_iter().map(T::from_json).collect(),
            Json::Null => Err(Error::new("expected a list")),
            // GraphQL coerces a single value to a list
            other => Ok(vec![T::from_json(other)?]),
        }
    }
}
