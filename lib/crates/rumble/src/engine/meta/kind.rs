//! The scalars and enums that columns are in the API.

use toasty_core::stmt::{Type, Value};

use crate::engine::Error;
use crate::engine::value::text::TextType;

/// The scalar kinds rumble maps to GraphQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScalarKind {
    String,
    Int,

    /// Integers beyond 32 bits, the `BigInt` scalar.
    BigInt,

    Float,

    /// A number with every digit it has, the `Decimal` scalar: text.
    Decimal,

    Boolean,
    Json,

    /// A point in time, ISO 8601 text.
    DateTime,

    /// A calendar date, `YYYY-MM-DD`.
    Date,

    /// One of [`Meta::enums`](super::Meta::enums), by index.
    Enum(usize),

    /// One of [`Meta::embedded`](super::Meta::embedded), by index.
    Embedded(usize),

    /// A primary or foreign key: `ID`, sent as a string whatever the
    /// column's type.
    Id,
}

impl ScalarKind {
    pub(crate) fn from_type(ty: &Type) -> Self {
        match ty {
            Type::List(item) => Self::from_type(item),
            Type::String => ScalarKind::String,
            Type::I8 | Type::I16 | Type::I32 | Type::U8 | Type::U16 => ScalarKind::Int,
            // an `Int` has 32 bits with a sign, which is too few for a `u32`
            Type::U32 | Type::I64 | Type::U64 => ScalarKind::BigInt,
            Type::F32 | Type::F64 => ScalarKind::Float,
            Type::Bool => ScalarKind::Boolean,
            other => match TextType::of(other) {
                Some(TextType::Timestamp | TextType::Zoned | TextType::DateTime) => ScalarKind::DateTime,
                Some(TextType::Date) => ScalarKind::Date,
                Some(TextType::Decimal | TextType::BigDecimal) => ScalarKind::Decimal,
                Some(_) => ScalarKind::String,
                None => ScalarKind::Json,
            },
        }
    }

    /// Kinds with a fixed GraphQL scalar, in registration order.
    pub(crate) const BUILT_IN: [ScalarKind; 9] = [
        ScalarKind::String,
        ScalarKind::Int,
        ScalarKind::BigInt,
        ScalarKind::Float,
        ScalarKind::Decimal,
        ScalarKind::Boolean,
        ScalarKind::Json,
        ScalarKind::DateTime,
        ScalarKind::Date,
    ];

    /// Supports `gt`, `lt` and friends.
    pub(crate) fn ordered(self) -> bool {
        !matches!(
            self,
            ScalarKind::Boolean | ScalarKind::Json | ScalarKind::Enum(_) | ScalarKind::Embedded(_) | ScalarKind::Id
        )
    }
}

/// A database enum, exposed as a GraphQL enum.
#[derive(Debug, Clone, PartialEq)]
pub struct EnumMeta {
    /// The GraphQL type name, e.g. `MoodEnum`.
    pub name: String,

    /// The names of its values in the API.
    pub values: Vec<String>,

    /// What the database holds for each of `values`; empty when that is the
    /// value itself.
    pub stored: Vec<Value>,
}

impl EnumMeta {
    /// Refuses JSON that is none of the values, nor a list of them.
    pub(crate) fn check(&self, json: &serde_json::Value) -> Result<(), Error> {
        match json {
            serde_json::Value::Null => Ok(()),
            serde_json::Value::Array(items) => items.iter().try_for_each(|item| self.check(item)),
            json if self.values.iter().any(|value| json == value) => Ok(()),
            json => Err(self.unknown(json)),
        }
    }

    fn unknown(&self, json: &serde_json::Value) -> Error {
        Error::new(format!("{json} is not a value of `{}`", self.name))
    }

    pub(super) fn to_json(&self, stored: &Value) -> serde_json::Value {
        match self.stored.iter().position(|s| s == stored) {
            Some(i) => self.values[i].clone().into(),
            None => crate::engine::value::to_json(stored),
        }
    }

    /// What the database holds for `json`: a value by its name, or as it is
    /// stored, which is how keys name it.
    pub(super) fn parse(&self, json: &serde_json::Value) -> Result<Value, Error> {
        let is_stored = |s: &Value| crate::engine::value::to_json(s) == *json;
        let index = self.values.iter().position(|v| json == v).or_else(|| self.stored.iter().position(is_stored));

        match index {
            Some(i) => Ok(self.stored[i].clone()),
            None => Err(self.unknown(json)),
        }
    }
}
