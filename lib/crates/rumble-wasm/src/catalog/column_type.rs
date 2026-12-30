//! What a type of Postgres is to Toasty and to GraphQL.

use rumble::engine::meta::ScalarKind;
use rumble::engine::{Error, sql_bridge};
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
