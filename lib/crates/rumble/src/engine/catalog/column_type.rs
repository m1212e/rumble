//! What a type of Postgres is to Toasty and to GraphQL.

use crate::engine::meta::ScalarKind;
use crate::engine::{Error, sql_bridge};

use super::CatalogEnum;
use toasty_core::schema::db;
use toasty_core::stmt::Type;

/// The type of a column in all three.
pub(super) struct ColumnType {
    pub ty: Type,

    /// How the database has it, unless that is what Toasty picks for `ty`:
    /// only such texts are searched.
    pub storage: Option<db::Type>,

    pub kind: ScalarKind,
}

impl ColumnType {
    fn new(ty: Type, storage: Option<db::Type>, kind: ScalarKind) -> Self {
        Self { ty, storage, kind }
    }

    /// Reads the type the catalog has. The values of an enum are of the kind
    /// `enum_kind`.
    pub fn of(name: &str, enum_kind: Option<ScalarKind>) -> Result<Self, Error> {
        if let Some(item) = name.strip_suffix("[]") {
            let Self { ty, storage, kind } = Self::of(item, enum_kind)?;
            let storage = storage.unwrap_or_else(|| default_storage(&ty));
            return Ok(Self::new(Type::List(Box::new(ty)), Some(db::Type::List(Box::new(storage))), kind));
        }

        let name = short_type(name);
        // read and written as text
        let text = |kind| Self::new(Type::String, Some(db::Type::Custom(name.to_owned())), kind);
        if let Some(kind) = enum_kind {
            // `schema.name`, each part quoted
            let quoted = name.split('.').map(sql_bridge::quoted).collect::<Vec<_>>().join(".");
            return Ok(Self::new(Type::String, Some(db::Type::Custom(quoted)), kind));
        }

        Ok(match name {
            "" => return Err(Error::new("empty column type")),
            "bool" => Self::new(Type::Bool, None, ScalarKind::Boolean),
            "i16" => Self::new(Type::I16, None, ScalarKind::Int),
            "i32" => Self::new(Type::I32, None, ScalarKind::Int),
            "i64" => Self::new(Type::I64, None, ScalarKind::BigInt),
            "f32" => Self::new(Type::F32, None, ScalarKind::Float),
            "f64" => Self::new(Type::F64, None, ScalarKind::Float),
            "string" => Self::new(Type::String, None, ScalarKind::String),
            "bytea" => Self::new(Type::Bytes, None, ScalarKind::String),
            "timestamp" | "timestamptz" => text(ScalarKind::DateTime),
            "date" => text(ScalarKind::Date),
            "numeric" => text(ScalarKind::Decimal),
            "json" | "jsonb" => text(ScalarKind::Json),
            "point" | "line" | "lseg" | "box" | "path" | "polygon" | "circle" | "geometry" => text(ScalarKind::Json),
            _ => text(ScalarKind::String),
        })
    }
}

impl ColumnType {
    /// The type for a driver that binds the types of Postgres itself. It has no
    /// text form to fall back to, so a type it does not know is an error.
    #[cfg(feature = "runtime-schema")]
    pub fn native(name: &str, values: Option<(&CatalogEnum, ScalarKind)>) -> Result<Self, Error> {
        if let Some(item) = name.strip_suffix("[]") {
            let Self { ty, storage, kind } = Self::native(item, values)?;
            let storage = storage.unwrap_or_else(|| default_storage(&ty));
            return Ok(Self::new(Type::List(Box::new(ty)), Some(db::Type::List(Box::new(storage))), kind));
        }

        // the driver panics for an enum in a statement of the planner, which has
        // not looked its type up, so it goes through text. Toasty's own `INSERT`
        // can't do that: writes of enums need another way
        if let Some((_, kind)) = values {
            return Self::of(name, Some(kind));
        }

        // Toasty's own default for a column is microseconds, as in Postgres
        let typed = |ty, storage, kind| Ok(Self::new(ty, Some(storage), kind));
        match short_type(name) {
            "uuid" => typed(Type::Uuid, db::Type::Uuid, ScalarKind::String),
            "timestamptz" => typed(Type::Timestamp, db::Type::Timestamp(6), ScalarKind::DateTime),
            "timestamp" => typed(Type::DateTime, db::Type::DateTime(6), ScalarKind::DateTime),
            "date" => typed(Type::Date, db::Type::Date, ScalarKind::Date),
            "numeric" => typed(Type::Decimal, db::Type::Numeric(None), ScalarKind::Decimal),
            "json" => typed(Type::String, db::Type::Json, ScalarKind::Json),
            "jsonb" => typed(Type::String, db::Type::Jsonb, ScalarKind::Json),
            "bool" | "i16" | "i32" | "i64" | "f32" | "f64" | "string" | "bytea" => Self::of(name, None),
            other => Err(Error::new(format!("the type `{other}` is not supported"))),
        }
    }

    #[cfg(not(feature = "runtime-schema"))]
    pub fn native(_: &str, _: Option<(&CatalogEnum, ScalarKind)>) -> Result<Self, Error> {
        Err(Error::new("native column types need the feature `runtime-schema`"))
    }
}

/// The short name of a Postgres type that has several, e.g. `i32` for `integer`.
fn short_type(ty: &str) -> &str {
    match ty {
        "boolean" => "bool",
        "smallint" | "smallserial" => "i16",
        "integer" | "serial" => "i32",
        "bigint" | "bigserial" => "i64",
        "real" => "f32",
        "double precision" => "f64",
        "text" | "varchar" | "char" | "character varying" | "character" => "string",
        "timestamp with time zone" => "timestamptz",
        "timestamp without time zone" => "timestamp",
        other => other,
    }
}

/// How Postgres has the items of an array.
fn default_storage(ty: &Type) -> db::Type {
    match ty {
        Type::Bool => db::Type::Boolean,
        Type::I16 => db::Type::Integer(2),
        Type::I32 => db::Type::Integer(4),
        Type::I64 => db::Type::Integer(8),
        Type::F32 => db::Type::Float(4),
        Type::F64 => db::Type::Float(8),
        Type::Bytes => db::Type::Blob,
        _ => db::Type::Text,
    }
}
