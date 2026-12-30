//! What the values of a type look like as JSON, found out by asking Serde.

use std::fmt;

use crate::engine::Json;
use serde::de::{self, DeserializeOwned, Deserializer, Visitor};
use serde_json::json;

/// The JSON Schema of what `T` reads; `None` if it may read anything.
///
/// ```ignore
/// #[serde(try_from = "String", into = "String")]
/// struct Slug(String); // { "type": "string" }
/// ```
pub fn json_schema<T: DeserializeOwned>() -> Option<Json> {
    T::deserialize(Asking).err()?.0.map(|name| json!({ "type": name }))
}

/// Has no value to read: it answers what it is asked for with an error that
/// names the type.
struct Asking;

#[derive(Debug)]
struct AskedFor(Option<&'static str>);

impl fmt::Display for AskedFor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "asked for {}", self.0.unwrap_or("anything"))
    }
}

impl std::error::Error for AskedFor {}

impl de::Error for AskedFor {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Self(None)
    }
}

macro_rules! asked_for {
    ($($json:literal: $($method:ident)*;)*) => {$($(
        fn $method<V: Visitor<'de>>(self, _: V) -> Result<V::Value, AskedFor> {
            Err(AskedFor(Some($json)))
        }
    )*)*};
}

impl<'de> Deserializer<'de> for Asking {
    type Error = AskedFor;

    asked_for! {
        "string": deserialize_char deserialize_str deserialize_string;
        "integer": deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64
            deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64;
        "number": deserialize_f32 deserialize_f64;
        "boolean": deserialize_bool;
        "array": deserialize_seq;
        "object": deserialize_map;
    }

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, AskedFor> {
        Err(AskedFor(None))
    }

    /// `struct Slug(String)` is the text in it.
    fn deserialize_newtype_struct<V: Visitor<'de>>(self, _: &'static str, visitor: V) -> Result<V::Value, AskedFor> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, _: usize, visitor: V) -> Result<V::Value, AskedFor> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: usize,
        visitor: V,
    ) -> Result<V::Value, AskedFor> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, AskedFor> {
        self.deserialize_map(visitor)
    }

    serde::forward_to_deserialize_any! {
        bytes byte_buf option unit unit_struct enum identifier ignored_any
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[test]
    fn types_as_serde_reads_them() {
        #[derive(Deserialize)]
        struct Count(#[allow(dead_code)] u32);

        #[derive(Deserialize)]
        #[serde(from = "f64")]
        struct Euros;

        impl From<f64> for Euros {
            fn from(_: f64) -> Self {
                Self
            }
        }

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Point {
            x: f64,
        }

        let of = |schema: Option<Json>| schema.map(|schema| schema["type"].as_str().unwrap().to_owned());
        assert_eq!(of(json_schema::<String>()).unwrap(), "string");
        assert_eq!(of(json_schema::<Count>()).unwrap(), "integer");
        assert_eq!(of(json_schema::<Euros>()).unwrap(), "number");
        assert_eq!(of(json_schema::<Point>()).unwrap(), "object");
        assert_eq!(of(json_schema::<(f64, f64)>()).unwrap(), "array");
        assert_eq!(of(json_schema::<Json>()), None);
    }
}
