//! The database models of a TypeScript app.
//!
//! Rust apps get their models from `#[derive(toasty::Model)]`. A TypeScript app
//! has no Rust structs: `lib/ts/catalog.ts` describes its Drizzle schema as a
//! [`Catalog`], which is turned into the same Toasty app schema at startup.

use std::collections::HashMap;
use std::sync::Arc;

use rumble_core::meta::{EnumMeta, ModelHints, ScalarKind};
use rumble_core::types::ScalarType;
use rumble_core::{Builder, Error, Runtime, scalars, sql_bridge};
use serde::Deserialize;
use toasty_core::driver::Driver;
use toasty_core::schema::Name;
use toasty_core::schema::app::{
    AutoStrategy, BelongsTo, Cardinality, Field, FieldId, FieldName, FieldPrimitive, FieldTy, ForeignKey,
    ForeignKeyField, Has, Index, IndexField, IndexId, Model, ModelId, ModelRoot, ModelSet, PrimaryKey,
};
use toasty_core::schema::db::{self, IndexOp, IndexScope};
use toasty_core::stmt;

mod resolve;

#[derive(Debug, Clone, Deserialize)]
pub struct Catalog {
    pub models: Vec<CatalogModel>,

    /// The host's own scalars that columns have, by name.
    #[serde(skip)]
    pub scalars: HashMap<String, ScalarType>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogModel {
    /// Name used to address the model from the host, e.g. `post`.
    pub name: String,

    /// Database table, e.g. `posts`.
    pub table: String,

    /// Postgres schema of the table; the connection's `search_path` without.
    #[serde(default)]
    pub schema: Option<String>,

    pub fields: Vec<CatalogField>,

    /// Relations to other models, for hosts that only know which columns they
    /// join: [`Catalog::resolved`] turns them into `belongsTo`, `hasMany` and
    /// `hasOne` fields.
    #[serde(default)]
    pub relations: Vec<CatalogRelation>,
}

fn yes() -> bool {
    true
}

/// Rows of `target` whose `to` columns equal the `from` columns of this model.
#[derive(Debug, Clone, Deserialize)]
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
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogField {
    pub name: String,

    /// Column name, when it differs from `name`.
    #[serde(default)]
    pub column: Option<String>,

    /// Column type, as Postgres names it (`integer`, `timestamp with time
    /// zone`) or short: `bool`, `i16`, `i32`, `i64`, `f32`, `f64`, `string`,
    /// `uuid`, `json`, `jsonb`, `timestamp`, `timestamptz`, `date`,
    /// `numeric`, or any other Postgres type name (read and written as
    /// text). A `[]` suffix makes it an array.
    #[serde(default, rename = "type")]
    pub ty: Option<String>,

    /// A database enum; `type` names the enum type in the database.
    #[serde(default, rename = "enum")]
    pub enum_: Option<CatalogEnum>,

    /// The scalar the API shows for the column, a built-in or one of
    /// [`Catalog::scalars`]; the one of its type without.
    #[serde(default)]
    pub scalar: Option<String>,

    #[serde(default)]
    pub nullable: bool,
    #[serde(default)]
    pub primary_key: bool,
    #[serde(default)]
    pub auto: bool,
    #[serde(default)]
    pub belongs_to: Option<CatalogBelongsTo>,
    #[serde(default)]
    pub has_many: Option<CatalogHasMany>,
    #[serde(default)]
    pub has_one: Option<CatalogHasMany>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogEnum {
    /// The GraphQL type name; derived from the name in the database without
    /// (`order_status` becomes `OrderStatusEnum`).
    #[serde(default)]
    pub name: String,

    pub values: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogBelongsTo {
    pub target: String,

    /// Fields on this model holding the foreign key.
    pub key: Vec<String>,

    /// The field on the target model that each of `key` references.
    pub references: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogHasMany {
    pub target: String,

    /// The `belongsTo` field on the target model that points back here.
    pub pair: String,

    /// Whether the one row of a `hasOne` is always there.
    #[serde(default)]
    pub required: bool,
}

/// Name lookups resolved once from the catalog.
#[derive(Debug, Clone, Default)]
struct Names {
    models: HashMap<String, ModelId>,
    fields: HashMap<(ModelId, String), usize>,
}

impl Names {
    fn of(catalog: &Catalog) -> Self {
        let mut names = Names::default();
        for (i, model) in catalog.models.iter().enumerate() {
            let id = ModelId(i);
            names.models.insert(model.name.clone(), id);

            for (j, field) in model.fields.iter().enumerate() {
                names.fields.insert((id, field.name.clone()), j);
            }
        }

        names
    }

    pub fn model(&self, name: &str) -> Result<ModelId, Error> {
        self.models.get(name).copied().ok_or_else(|| Error::new(format!("unknown model `{name}`")))
    }

    pub fn field(&self, model: ModelId, name: &str) -> Result<usize, Error> {
        self.fields
            .get(&(model, name.to_string()))
            .copied()
            .ok_or_else(|| Error::new(format!("unknown field `{name}` on `{}`", self.model_name(model))))
    }

    fn model_name(&self, id: ModelId) -> &str {
        self.models.iter().find(|(_, model)| **model == id).map_or("", |(name, _)| name)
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

/// The Toasty type, storage type and GraphQL kind of a catalog column type.
fn column_type(ty: &str, enum_kind: Option<ScalarKind>) -> Result<(stmt::Type, Option<db::Type>, ScalarKind), Error> {
    if let Some(inner) = ty.strip_suffix("[]") {
        let (t, storage, kind) = column_type(inner, enum_kind)?;
        let storage = storage.unwrap_or_else(|| default_storage(&t));
        return Ok((stmt::Type::List(Box::new(t)), Some(db::Type::List(Box::new(storage))), kind));
    }

    let ty = short_type(ty);
    let custom = |kind| (stmt::Type::String, Some(db::Type::Custom(ty.to_string())), kind);
    if let Some(kind) = enum_kind {
        // `schema.name`, each part quoted
        let quoted = ty.split('.').map(|p| format!("\"{}\"", p.replace('"', "\"\""))).collect::<Vec<_>>().join(".");
        return Ok((stmt::Type::String, Some(db::Type::Custom(quoted)), kind));
    }

    Ok(match ty {
        "bool" => (stmt::Type::Bool, None, ScalarKind::Boolean),
        "i16" => (stmt::Type::I16, None, ScalarKind::Int),
        "i32" => (stmt::Type::I32, None, ScalarKind::Int),
        "i64" => (stmt::Type::I64, None, ScalarKind::BigInt),
        "f32" => (stmt::Type::F32, None, ScalarKind::Float),
        "f64" => (stmt::Type::F64, None, ScalarKind::Float),
        "string" => (stmt::Type::String, None, ScalarKind::String),
        "json" | "jsonb" => custom(ScalarKind::Json),
        "timestamp" | "timestamptz" => custom(ScalarKind::DateTime),
        "date" => custom(ScalarKind::Date),
        "numeric" => custom(ScalarKind::Float),
        "point" | "line" | "lseg" | "box" | "path" | "polygon" | "circle" | "geometry" => custom(ScalarKind::Json),
        "bytea" => (stmt::Type::Bytes, None, ScalarKind::String),
        "" => return Err(Error::new("empty column type")),
        _ => custom(ScalarKind::String),
    })
}

fn default_storage(ty: &stmt::Type) -> db::Type {
    match ty {
        stmt::Type::Bool => db::Type::Boolean,
        stmt::Type::I16 => db::Type::Integer(2),
        stmt::Type::I32 => db::Type::Integer(4),
        stmt::Type::I64 => db::Type::Integer(8),
        stmt::Type::F32 => db::Type::Float(4),
        stmt::Type::F64 => db::Type::Float(8),
        stmt::Type::Bytes => db::Type::Blob,
        _ => db::Type::Text,
    }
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

    /// Builds the Toasty models, and what their schema does not say about them.
    pub fn build(&self) -> Result<(ModelSet, ModelHints), Error> {
        let catalog = self.clone().resolved()?;
        check_tables(&catalog.models)?;

        let names = Names::of(&catalog);
        let mut hints = ModelHints { host_names: true, ..Default::default() };
        let mut models = catalog
            .models
            .iter()
            .enumerate()
            .map(|(i, model)| model.build(ModelId(i), &names, &mut hints))
            .collect::<Result<Vec<_>, _>>()?;

        pair_belongs_to(&mut models);

        let mut set = ModelSet::new();
        for model in models {
            set.add(model);
        }

        hints.scalars = catalog.column_scalars()?;
        hints.names = names.models.into_iter().map(|(name, id)| (id, name)).collect();
        Ok((set, hints))
    }

    /// The scalar per (model, field index).
    fn column_scalars(&self) -> Result<HashMap<(ModelId, usize), Arc<ScalarType>>, Error> {
        let known: HashMap<String, Arc<ScalarType>> = scalars::built_in()
            .chain(self.scalars.values().cloned())
            .map(|scalar| (scalar.name.clone(), Arc::new(scalar)))
            .collect();

        let mut found = HashMap::new();
        for (i, model) in self.models.iter().enumerate() {
            for (index, field) in model.fields.iter().enumerate() {
                let Some(name) = &field.scalar else { continue };
                let scalar = known.get(name).ok_or_else(|| {
                    Error::new(format!("{}.{}: there is no scalar called `{name}`", model.name, field.name))
                })?;

                found.insert((ModelId(i), index), scalar.clone());
            }
        }

        Ok(found)
    }
}

impl CatalogModel {
    fn build(&self, id: ModelId, names: &Names, hints: &mut ModelHints) -> Result<Model, Error> {
        let fields = self
            .fields
            .iter()
            .enumerate()
            .map(|(index, field)| self.field(FieldId { model: id, index }, field, names, hints))
            .collect::<Result<Vec<_>, _>>()?;

        let primary_key: Vec<FieldId> = fields.iter().filter(|f| f.primary_key).map(|f| f.id).collect();
        if primary_key.is_empty() {
            return Err(Error::new(format!("table \"{}\" has no primary key", self.table)));
        }

        let foreign_keys = fields.iter().filter_map(|field| match &field.ty {
            FieldTy::BelongsTo(relation) => Some(relation.foreign_key.fields.iter().map(|f| f.source).collect()),
            _ => None,
        });

        Ok(Model::Root(ModelRoot {
            id,
            name: Name::new(&self.name),
            comment: None,
            indices: indices(id, primary_key.clone(), foreign_keys.collect()),
            primary_key: PrimaryKey { fields: primary_key, index: IndexId { model: id, index: 0 } },
            fields,
            table_name: sql_bridge::table_name(self.schema.as_deref(), &self.table),
            version_field: None,
        }))
    }

    fn field(&self, id: FieldId, field: &CatalogField, names: &Names, hints: &mut ModelHints) -> Result<Field, Error> {
        let ty = if let Some(relation) = &field.belongs_to {
            belongs_to(id.model, relation, names)?
        } else if let Some(relation) = &field.has_many {
            has_relation(relation, true, names)?
        } else if let Some(relation) = &field.has_one {
            if relation.required {
                hints.required.insert(id);
            }

            has_relation(relation, false, names)?
        } else {
            FieldTy::Primitive(self.column(id, field, hints)?)
        };

        Ok(Field {
            id,
            name: FieldName {
                app: Some(field.name.clone()),
                storage: Some(sql_bridge::escaped(field.column.as_ref().unwrap_or(&field.name))),
            },
            comment: None,
            deferred: !matches!(ty, FieldTy::Primitive(_)),
            ty,
            nullable: field.nullable,
            primary_key: field.primary_key,
            auto: field.auto.then_some(AutoStrategy::Increment),
            versionable: false,
            constraints: vec![],
            variant: None,
            shared: None,
        })
    }

    /// The type of a plain column. Its GraphQL kind goes into `hints`.
    fn column(&self, id: FieldId, field: &CatalogField, hints: &mut ModelHints) -> Result<FieldPrimitive, Error> {
        let ty = field.ty.as_deref().ok_or_else(|| Error::new(format!("field `{}` has no type", field.name)))?;
        let dimensions = ty.matches("[]").count();
        if dimensions > 1 {
            let column = field.column.as_ref().unwrap_or(&field.name);
            return Err(Error::new(format!("column \"{column}\" has {dimensions} dimensions; only one is supported")));
        }

        let enum_kind = field.enum_.as_ref().map(|e| ScalarKind::Enum(enum_index(&mut hints.enums, e)));
        let (ty, storage_ty, kind) = column_type(ty, enum_kind)
            .map_err(|e| Error::new(format!("{}.{}: {}", self.name, field.name, e.message())))?;

        hints.kinds.insert((id.model, id.index), kind);
        Ok(FieldPrimitive { ty, storage_ty, serialize: None })
    }
}

/// Refuses two models of one table: which of them would a change concern?
fn check_tables(models: &[CatalogModel]) -> Result<(), Error> {
    let mut tables = HashMap::new();
    for model in models {
        if let Some(other) = tables.insert((&model.schema, &model.table), &model.name) {
            return Err(Error::new(format!(
                "`{other}` and `{}` are both the table \"{}\"; keep one of them in your schema",
                model.name, model.table
            )));
        }
    }

    Ok(())
}

/// The index of the enum in `enums`, added on first use.
fn enum_index(enums: &mut Vec<EnumMeta>, e: &CatalogEnum) -> usize {
    if let Some(i) = enums.iter().position(|x| x.name == e.name) {
        return i;
    }

    enums.push(EnumMeta { name: e.name.clone(), values: e.values.clone(), stored: vec![] });
    enums.len() - 1
}

fn belongs_to(model: ModelId, bt: &CatalogBelongsTo, names: &Names) -> Result<FieldTy, Error> {
    let target = names.model(&bt.target)?;
    let field = |model, name| Ok::<_, Error>(FieldId { model, index: names.field(model, name)? });
    let fields = bt
        .key
        .iter()
        .zip(&bt.references)
        .map(|(key, reference)| Ok(ForeignKeyField { source: field(model, key)?, target: field(target, reference)? }))
        .collect::<Result<_, Error>>()?;

    Ok(FieldTy::BelongsTo(BelongsTo {
        target,
        expr_ty: stmt::Type::Model(target),
        pair: None,
        foreign_key: ForeignKey { fields },
    }))
}

fn has_relation(has: &CatalogHasMany, many: bool, names: &Names) -> Result<FieldTy, Error> {
    let target = names.model(&has.target)?;
    let pair_id = FieldId { model: target, index: names.field(target, &has.pair)? };
    let (expr_ty, cardinality) = if many {
        let singular = Name::new(&has.target);
        (stmt::Type::List(Box::new(stmt::Type::Model(target))), Cardinality::Many { singular })
    } else {
        (stmt::Type::Model(target), Cardinality::One)
    };

    Ok(FieldTy::Has(Has { target, expr_ty, cardinality, pair_id }))
}

/// The primary key index, then one per foreign key: Toasty only queries a
/// has-many through an index on the foreign key. The index is app-level
/// metadata here (rumble never pushes the schema), so every belongs-to key
/// gets one, unless the primary key has the same columns.
fn indices(model: ModelId, pk: Vec<FieldId>, foreign_keys: Vec<Vec<FieldId>>) -> Vec<Index> {
    let index = |index: usize, fields: Vec<FieldId>, primary_key: bool| Index {
        id: IndexId { model, index },
        name: None,
        fields: fields
            .into_iter()
            .map(|field| IndexField { field, op: IndexOp::Eq, scope: IndexScope::Partition })
            .collect(),
        unique: primary_key,
        primary_key,
    };

    let mut indexed = vec![pk];
    for fields in foreign_keys {
        if !indexed.contains(&fields) {
            indexed.push(fields);
        }
    }

    indexed.into_iter().enumerate().map(|(i, fields)| index(i, fields, i == 0)).collect()
}

/// Points every belongs-to at the has-many that names it as its pair.
fn pair_belongs_to(models: &mut [Model]) {
    let pairs: Vec<(FieldId, FieldId)> = models
        .iter()
        .flat_map(|m| m.fields().iter())
        .filter_map(|f| match &f.ty {
            FieldTy::Has(has) => Some((has.pair_id, f.id)),
            _ => None,
        })
        .collect();

    for (belongs_to, has) in pairs {
        let model = &mut models[belongs_to.model.0];
        if let FieldTy::BelongsTo(bt) = &mut model.as_root_mut_unwrap().fields[belongs_to.index].ty {
            bt.pair = Some(has);
        }
    }
}
