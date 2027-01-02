//! Models from a description instead of `#[derive(toasty::Model)]`.
//!
//! A TypeScript app has no Rust structs: `lib/ts/catalog.ts` describes its
//! Drizzle schema as a [`Catalog`]. For tables made while a Rust app runs,
//! the API reads one from Postgres (`api/runtime_schema`). Both become the same
//! Toasty app schema as derived models.

mod build;
mod column_type;
mod resolve;

use std::collections::HashMap;

use crate::engine::meta::ScalarKind;
use crate::engine::types::ScalarType;
use crate::engine::{Builder, Error, Runtime, sql_bridge};
use serde::Deserialize;
use toasty_core::driver::Driver;
use toasty_core::schema::app::ModelId;

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct Catalog {
    pub models: Vec<CatalogModel>,

    /// The host's own scalars that columns have, by name.
    #[serde(skip)]
    pub scalars: HashMap<String, ScalarType>,

    /// Derived models that relations may lead to.
    #[serde(skip)]
    pub fixed: Vec<FixedModel>,

    /// Whether the driver binds the types of Postgres by itself, as the native
    /// one does. Without it dates, numerics and the like travel as text.
    #[serde(skip)]
    pub native_types: bool,
}

/// A model from `#[derive(toasty::Model)]` next to the described ones.
#[derive(Debug, Clone)]
pub struct FixedModel {
    /// What `target` calls it.
    pub name: String,
    pub id: ModelId,

    /// The columns of its primary key.
    pub key: Vec<String>,

    /// Its fields by the name of their column.
    pub fields: HashMap<String, usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct CatalogModel {
    /// Name used to address the model from the host, e.g. `post`.
    pub name: String,

    /// Database table, e.g. `posts`.
    pub table: String,

    /// Postgres schema of the table; the connection's `search_path` without.
    #[serde(default)]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub schema: Option<String>,

    pub fields: Vec<CatalogField>,

    /// Relations to other models, for hosts that only know which columns they
    /// join: the engine turns them into `belongsTo`, `hasMany` and `hasOne`
    /// fields.
    #[serde(default)]
    pub relations: Vec<CatalogRelation>,
}

fn yes() -> bool {
    true
}

/// Rows of `target` whose `to` columns equal the `from` columns of this model.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct CatalogRelation {
    pub name: String,
    pub target: String,

    /// Whether it is a list.
    pub many: bool,

    /// Whether the one row may be missing, or be hidden from the caller.
    #[serde(default = "yes")]
    pub optional: bool,

    pub from: Vec<String>,
    pub to: Vec<String>,

    /// The table that holds which rows are related.
    #[serde(default)]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub through: Option<CatalogJunction>,
}

/// The table between the two of a relation.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct CatalogJunction {
    pub model: String,

    /// Its fields that hold the values of the relation's `from`.
    pub from: Vec<String>,

    /// Its fields that hold the values of the relation's `to`.
    pub to: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
#[serde(rename_all = "camelCase")]
pub struct CatalogField {
    pub name: String,

    /// Column name, when it differs from `name`.
    #[serde(default)]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub column: Option<String>,

    /// Column type, as Postgres names it (`integer`, `timestamp with time
    /// zone`) or short: `bool`, `i16`, `i32`, `i64`, `f32`, `f64`, `string`,
    /// `uuid`, `json`, `jsonb`, `timestamp`, `timestamptz`, `date`,
    /// `numeric`, or any other Postgres type name (read and written as
    /// text). A `[]` suffix makes it an array.
    #[serde(default, rename = "type")]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub ty: Option<String>,

    /// What a `numeric` is to the app and its clients; text without.
    #[serde(default)]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub mode: Option<NumericMode>,

    /// How many digits of a second a timestamp keeps; six without.
    #[serde(default)]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub precision: Option<u8>,

    /// A database enum; `type` names the enum type in the database.
    #[serde(default, rename = "enum")]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub enum_: Option<CatalogEnum>,

    /// The scalar the API shows for the column, a built-in or one of the
    /// app's own; the one of its type without.
    #[serde(default)]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub scalar: Option<String>,

    #[serde(default)]
    pub nullable: bool,
    #[serde(default)]
    pub primary_key: bool,
    #[serde(default)]
    pub auto: bool,
    #[serde(default)]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub belongs_to: Option<CatalogBelongsTo>,
    #[serde(default)]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub has_many: Option<CatalogHasMany>,
    #[serde(default)]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub has_one: Option<CatalogHasMany>,

    /// Its column leads to another table, which the catalog may lack. Only looked
    /// at with `native_types`.
    #[serde(skip)]
    pub leads: bool,

    /// The table a relation leads through.
    #[serde(default)]
    #[cfg_attr(feature = "typescript", tsify(optional))]
    pub through: Option<CatalogJunction>,
}

/// What Drizzle reads a `numeric` as instead of its text.
#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
#[serde(rename_all = "lowercase")]
pub enum NumericMode {
    /// Rounded to 64 bits, the API's `Float`.
    Number,

    /// Whole numbers, the API's `BigInt`.
    Bigint,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct CatalogEnum {
    /// The GraphQL type name; derived from the name in the database without
    /// (`order_status` becomes `OrderStatusEnum`).
    #[serde(default)]
    pub name: String,

    pub values: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct CatalogBelongsTo {
    pub target: String,

    /// Fields on this model holding the foreign key.
    pub key: Vec<String>,

    /// The field on the target model that each of `key` references.
    pub references: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct CatalogHasMany {
    pub target: String,

    /// The `belongsTo` field on the target model that points back here.
    pub pair: String,

    /// Whether the one row of a `hasOne` is always there.
    #[serde(default)]
    pub required: bool,
}

/// Why a native driver has no such column, if it has none.
pub fn unsupported_type(ty: &str, values: Option<&CatalogEnum>) -> Option<Error> {
    if ty.matches("[]").count() > 1 {
        return Some(Error::new("only one dimension is supported"));
    }

    column_type::ColumnType::native(ty, values.map(|values| (values, ScalarKind::Enum(0)))).err()
}

impl Catalog {
    pub fn from_json(json: &str) -> Result<Self, Error> {
        serde_json::from_str(json).map_err(|e| Error::new(format!("invalid catalog: {e}")))
    }

    /// With `relations` turned into fields and every enum named, as
    /// [`Catalog::build`] needs it.
    pub fn resolved(mut self) -> Result<Self, Error> {
        resolve::enum_names(&mut self)?;
        resolve::relations(&mut self)?;
        Ok(self)
    }

    /// Connects through `driver` to the models.
    pub async fn connect(&self, driver: impl Driver, runtime: Runtime) -> Result<Builder, Error> {
        let (models, hints) = self.build()?;
        let mut db = toasty::Db::builder();
        db.models(models)
            .pool_health_check_interval(None)
            .pool_wait_timeout(None)
            .pool_create_timeout(None)
            // the driver caps it (`Driver::max_connections`)
            .max_pool_size(64);

        let db = db.build(sql_bridge::Bridge(driver)).await?;
        Builder::with_hints(db, &hints, runtime)
    }
}
